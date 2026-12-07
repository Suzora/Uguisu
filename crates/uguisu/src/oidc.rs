//! Signing in through an OpenID Connect provider, such as Pocket ID.
//!
//! The authorization code flow with PKCE. The provider is asked for its endpoints at every
//! attempt, so that a provider that is down or has changed its keys never stops Uguisu from
//! starting, and no keys are kept. ID tokens are checked here: only RS256 signatures, against
//! the provider's published keys, verified with `ring` (already used for TLS).
//!
//! The password stays as the way in when the provider is unavailable.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;

/// How long a started sign-in may take until the provider sends the browser back.
const PENDING_TTL: Duration = Duration::from_secs(600);
/// Started sign-ins kept at most; the route is public, so the table must not grow without end.
const PENDING_MAX: usize = 64;
/// Tolerance for clocks that are slightly apart.
const LEEWAY: i64 = 60;

/// Name of the cookie that ties a started sign-in to the browser that started it.
pub const STATE_COOKIE: &str = "uguisu_oidc";

/// No `Debug`: it holds the client secret.
#[derive(Clone)]
pub struct Config {
    /// Issuer as the provider names itself, e.g. `https://id.example.org`.
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// If set, only accounts in this group of the provider may sign in.
    pub group: Option<String>,
    /// Shown on the sign-in button.
    pub name: String,
    /// `<UGUISU_BASE_URL>/login/oidc/callback`; registered with the provider as is.
    pub redirect_uri: String,
}

/// Why a sign-in through the provider did not succeed. Each has a sentence for the person.
#[derive(Debug)]
pub enum Failure {
    /// The provider could not be reached or answered something unusable.
    Unavailable(anyhow::Error),
    /// The answer did not belong to a sign-in started here, or did not check out.
    Refused(anyhow::Error),
    /// The account is not in the configured group.
    NotAllowed,
    /// The provider reported an error, e.g. the person cancelled.
    Cancelled,
}

struct Pending {
    verifier: String,
    nonce: String,
    started: Instant,
}

pub struct Oidc {
    config: Config,
    http: reqwest::Client,
    pending: Mutex<HashMap<String, Pending>>,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    userinfo_endpoint: Option<String>,
}

#[derive(Deserialize)]
struct TokenAnswer {
    id_token: String,
    access_token: Option<String>,
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Jwk {
    kty: String,
    kid: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: Option<String>,
}

#[derive(Deserialize)]
pub struct Callback {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
}

fn random_text(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).expect("operating system random source unavailable");
    URL_SAFE_NO_PAD.encode(buffer)
}

impl Oidc {
    pub fn new(config: Config) -> Result<Self> {
        // Its own client: the provider is configured by the owner and may sit in the home
        // network, which feeds may not; redirects are not followed, as OAuth asks.
        let http = reqwest::Client::builder()
            .user_agent(concat!("Uguisu/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .context("cannot build the HTTP client for sign-in")?;
        Ok(Self {
            config,
            http,
            pending: Mutex::new(HashMap::new()),
        })
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        let response = self.http.get(url).send().await?;
        if !response.status().is_success() {
            bail!("{url} answered {}", response.status());
        }
        Ok(response.json().await?)
    }

    async fn discover(&self) -> Result<Discovery> {
        let url = format!(
            "{}/.well-known/openid-configuration",
            self.config.issuer.trim_end_matches('/')
        );
        let discovery: Discovery = self.get_json(&url).await?;
        if discovery.issuer.trim_end_matches('/') != self.config.issuer.trim_end_matches('/') {
            bail!("the provider names itself {}", discovery.issuer);
        }
        Ok(discovery)
    }

    /// Starts a sign-in: returns the provider's address to send the browser to, and the value
    /// for [`STATE_COOKIE`].
    pub async fn begin(&self) -> Result<(String, String), Failure> {
        let discovery = self.discover().await.map_err(Failure::Unavailable)?;
        let state = random_text(24);
        let nonce = random_text(24);
        let verifier = random_text(48);
        let challenge = URL_SAFE_NO_PAD.encode(ring::digest::digest(
            &ring::digest::SHA256,
            verifier.as_bytes(),
        ));
        let mut url = reqwest::Url::parse(&discovery.authorization_endpoint)
            .map_err(|e| Failure::Unavailable(anyhow!("authorization endpoint: {e}")))?;
        let mut scope = "openid profile email".to_string();
        if self.config.group.is_some() {
            scope.push_str(" groups");
        }
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.config.client_id)
            .append_pair("redirect_uri", &self.config.redirect_uri)
            .append_pair("scope", &scope)
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");

        self.remember(
            state.clone(),
            Pending {
                verifier,
                nonce,
                started: Instant::now(),
            },
        );
        Ok((url.into(), state))
    }

    /// Keeps a started sign-in, within [`PENDING_TTL`] and [`PENDING_MAX`].
    fn remember(&self, state: String, entry: Pending) {
        let mut pending = self.pending.lock().unwrap();
        let now = entry.started;
        pending.retain(|_, p| now.duration_since(p.started) < PENDING_TTL);
        while pending.len() >= PENDING_MAX {
            // The oldest make room; a person who started that long ago starts again.
            let Some(oldest) = pending
                .iter()
                .min_by_key(|(_, p)| p.started)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            pending.remove(&oldest);
        }
        pending.insert(state, entry);
    }

    /// Finishes a sign-in when the provider sends the browser back. `cookie` is the value of
    /// [`STATE_COOKIE`] the browser brought along. Returns the account's subject.
    pub async fn finish(
        &self,
        cookie: Option<&str>,
        callback: Callback,
    ) -> Result<String, Failure> {
        if callback.error.is_some() {
            // Still forget the started sign-in.
            if let Some(state) = &callback.state {
                self.pending.lock().unwrap().remove(state);
            }
            return Err(Failure::Cancelled);
        }
        let state = callback
            .state
            .ok_or_else(|| Failure::Refused(anyhow!("no state")))?;
        if cookie != Some(state.as_str()) {
            return Err(Failure::Refused(anyhow!(
                "the state does not belong to this browser"
            )));
        }
        // Single use: taken out whatever happens next.
        let pending = self
            .pending
            .lock()
            .unwrap()
            .remove(&state)
            .filter(|p| p.started.elapsed() < PENDING_TTL)
            .ok_or_else(|| Failure::Refused(anyhow!("unknown or expired state")))?;
        let code = callback
            .code
            .ok_or_else(|| Failure::Refused(anyhow!("no code")))?;

        let discovery = self.discover().await.map_err(Failure::Unavailable)?;
        let answer = self
            .http
            .post(&discovery.token_endpoint)
            .basic_auth(&self.config.client_id, Some(&self.config.client_secret))
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("redirect_uri", self.config.redirect_uri.as_str()),
                ("code_verifier", pending.verifier.as_str()),
            ])
            .send()
            .await
            .map_err(|e| Failure::Unavailable(e.into()))?;
        if !answer.status().is_success() {
            return Err(Failure::Refused(anyhow!(
                "the token endpoint answered {}",
                answer.status()
            )));
        }
        let tokens: TokenAnswer = answer
            .json()
            .await
            .map_err(|e| Failure::Refused(anyhow!("token answer: {e}")))?;

        let jwks: Jwks = self
            .get_json(&discovery.jwks_uri)
            .await
            .map_err(Failure::Unavailable)?;
        let claims = verify_id_token(&tokens.id_token, &jwks).map_err(Failure::Refused)?;
        check_claims(&claims, &self.config, &pending.nonce, now_unix())
            .map_err(Failure::Refused)?;
        let subject = claims["sub"]
            .as_str()
            .ok_or_else(|| Failure::Refused(anyhow!("no subject")))?
            .to_string();

        if let Some(group) = &self.config.group {
            let mut groups = claims.get("groups").cloned();
            // Some providers give groups only on asking.
            if groups.is_none()
                && let (Some(endpoint), Some(token)) =
                    (&discovery.userinfo_endpoint, &tokens.access_token)
            {
                let info: serde_json::Value = self
                    .http
                    .get(endpoint)
                    .bearer_auth(token)
                    .send()
                    .await
                    .map_err(|e| Failure::Unavailable(e.into()))?
                    .json()
                    .await
                    .map_err(|e| Failure::Unavailable(e.into()))?;
                // The userinfo answer must be about the same account.
                if info["sub"].as_str() != Some(subject.as_str()) {
                    return Err(Failure::Refused(anyhow!("userinfo for another account")));
                }
                groups = info.get("groups").cloned();
            }
            let member = groups
                .as_ref()
                .and_then(|g| g.as_array())
                .is_some_and(|g| g.iter().any(|v| v.as_str() == Some(group.as_str())));
            if !member {
                return Err(Failure::NotAllowed);
            }
        }
        Ok(subject)
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn decode(part: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(part).context("not base64url")
}

/// Checks the signature of an ID token (RS256 only) and returns its claims.
fn verify_id_token(token: &str, jwks: &Jwks) -> Result<serde_json::Value> {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        bail!("not a signed token");
    };
    let header: Header = serde_json::from_slice(&decode(header)?).context("token header")?;
    // Never take the algorithm from the token at its word.
    if header.alg != "RS256" {
        bail!("unsupported signature algorithm {}", header.alg);
    }
    let candidates: Vec<&Jwk> = jwks
        .keys
        .iter()
        .filter(|k| k.kty == "RSA" && k.usage.as_deref().is_none_or(|u| u == "sig"))
        .filter(|k| header.kid.is_none() || k.kid == header.kid)
        .collect();
    let [key] = candidates.as_slice() else {
        bail!("no single matching key among the provider's keys");
    };
    let (Some(n), Some(e)) = (&key.n, &key.e) else {
        bail!("the key has no modulus or exponent");
    };
    let public = ring::signature::RsaPublicKeyComponents {
        n: decode(n)?,
        e: decode(e)?,
    };
    let signed = &token[..header_and_payload_len(token)];
    public
        .verify(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            signed.as_bytes(),
            &decode(signature)?,
        )
        .map_err(|_| anyhow!("the signature does not match"))?;
    serde_json::from_slice(&decode(payload)?).context("token claims")
}

fn header_and_payload_len(token: &str) -> usize {
    token.rfind('.').unwrap_or(token.len())
}

/// The checks of OpenID Connect Core 3.1.3.7 that apply here.
fn check_claims(claims: &serde_json::Value, config: &Config, nonce: &str, now: i64) -> Result<()> {
    let issuer = claims["iss"].as_str().unwrap_or_default();
    if issuer.trim_end_matches('/') != config.issuer.trim_end_matches('/') {
        bail!("issued by {issuer}");
    }
    let audience: Vec<&str> = match &claims["aud"] {
        serde_json::Value::String(one) => vec![one.as_str()],
        serde_json::Value::Array(many) => many.iter().filter_map(|v| v.as_str()).collect(),
        _ => vec![],
    };
    if !audience.contains(&config.client_id.as_str()) {
        bail!("issued for another client");
    }
    if audience.len() > 1 && claims["azp"].as_str() != Some(config.client_id.as_str()) {
        bail!("issued for several clients, not authorised for this one");
    }
    let expires = claims["exp"].as_i64().context("no expiry")?;
    if expires + LEEWAY < now {
        bail!("expired");
    }
    if claims["iat"]
        .as_i64()
        .is_some_and(|issued| issued > now + LEEWAY)
    {
        bail!("issued in the future");
    }
    if claims["nonce"].as_str() != Some(nonce) {
        bail!("the nonce does not match");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    //! A small provider for tests: discovery, keys, token and userinfo endpoints. Tokens are
    //! signed with a key made for these tests only.

    use super::*;
    use axum::extract::{Form, State};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::sync::Arc;

    /// A 2048-bit RSA key in PKCS#8, made with `openssl genpkey` for these tests only.
    const TEST_KEY: &[u8] = include_bytes!("../testdata/oidc-test-key.pk8");

    /// What the test provider puts into the next ID token.
    #[derive(Clone)]
    pub struct Issue {
        pub audience: serde_json::Value,
        pub groups: Option<Vec<String>>,
        /// `None`: the nonce of the request.
        pub nonce: Option<String>,
        pub expires_in: i64,
        pub sign_with_other_key: bool,
        /// Groups the userinfo endpoint answers with.
        pub userinfo_groups: Option<Vec<String>>,
        /// `iss` in the token, if not the provider's own.
        pub token_issuer: Option<String>,
        /// The issuer the discovery document names, if not the provider's own.
        pub discovery_issuer: Option<String>,
    }

    impl Default for Issue {
        fn default() -> Self {
            Self {
                audience: serde_json::json!("uguisu"),
                groups: Some(vec!["admins".into()]),
                nonce: None,
                expires_in: 300,
                sign_with_other_key: false,
                userinfo_groups: None,
                token_issuer: None,
                discovery_issuer: None,
            }
        }
    }

    pub struct Provider {
        pub issuer: String,
        pub issue: Mutex<Issue>,
        /// The nonce of the last authorization request, keyed by the code handed out.
        codes: Mutex<HashMap<String, String>>,
        key: ring::signature::RsaKeyPair,
    }

    impl Provider {
        /// The address the test can follow from the authorization request: hands out a code
        /// for the request's nonce and returns the callback query.
        pub fn authorize(&self, authorization_url: &str) -> (String, String) {
            let url = reqwest::Url::parse(authorization_url).unwrap();
            let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
            let code = random_text(12);
            self.codes
                .lock()
                .unwrap()
                .insert(code.clone(), query["nonce"].clone());
            (code, query["state"].clone())
        }

        fn sign(&self, claims: &serde_json::Value, other_key: bool) -> String {
            let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","kid":"test"}"#);
            let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
            let signed = format!("{header}.{payload}");
            let rng = ring::rand::SystemRandom::new();
            let other;
            let key = if other_key {
                other = ring::signature::RsaKeyPair::from_pkcs8(TEST_KEY_OTHER).unwrap();
                &other
            } else {
                &self.key
            };
            let mut signature = vec![0; key.public().modulus_len()];
            key.sign(
                &ring::signature::RSA_PKCS1_SHA256,
                &rng,
                signed.as_bytes(),
                &mut signature,
            )
            .unwrap();
            format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
        }
    }

    /// A second test key, to sign tokens the provider's published key does not match.
    const TEST_KEY_OTHER: &[u8] = include_bytes!("../testdata/oidc-other-key.pk8");

    /// Starts the test provider on a free local port.
    pub async fn start_provider() -> Arc<Provider> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let provider = Arc::new(Provider {
            issuer: issuer.clone(),
            issue: Mutex::new(Issue::default()),
            codes: Mutex::new(HashMap::new()),
            key: ring::signature::RsaKeyPair::from_pkcs8(TEST_KEY).unwrap(),
        });
        let app =
            Router::new()
                .route(
                    "/.well-known/openid-configuration",
                    get(|State(p): State<Arc<Provider>>| async move {
                        let issuer = p.issue.lock().unwrap().discovery_issuer.clone();
                        Json(serde_json::json!({
                            "issuer": issuer.unwrap_or_else(|| p.issuer.clone()),
                            "authorization_endpoint": format!("{}/authorize", p.issuer),
                            "token_endpoint": format!("{}/token", p.issuer),
                            "jwks_uri": format!("{}/jwks", p.issuer),
                            "userinfo_endpoint": format!("{}/userinfo", p.issuer),
                        }))
                    }),
                )
                .route(
                    "/jwks",
                    get(|State(p): State<Arc<Provider>>| async move {
                        let public =
                            ring::rsa::PublicKeyComponents::<Vec<u8>>::from(p.key.public());
                        Json(serde_json::json!({ "keys": [{
                            "kty": "RSA", "kid": "test", "use": "sig", "alg": "RS256",
                            "n": URL_SAFE_NO_PAD.encode(&public.n),
                            "e": URL_SAFE_NO_PAD.encode(&public.e),
                        }]}))
                    }),
                )
                .route(
                    "/token",
                    post(
                        |State(p): State<Arc<Provider>>,
                         Form(form): Form<HashMap<String, String>>| async move {
                            let Some(nonce) = p.codes.lock().unwrap().remove(&form["code"]) else {
                                return Err(axum::http::StatusCode::BAD_REQUEST);
                            };
                            let issue = p.issue.lock().unwrap().clone();
                            let now = now_unix();
                            let mut claims = serde_json::json!({
                                "iss": issue.token_issuer.unwrap_or_else(|| p.issuer.clone()),
                                "sub": "owner", "aud": issue.audience,
                                "exp": now + issue.expires_in, "iat": now,
                                "nonce": issue.nonce.unwrap_or(nonce),
                            });
                            if let Some(groups) = &issue.groups {
                                claims["groups"] = serde_json::json!(groups);
                            }
                            Ok(Json(serde_json::json!({
                                "id_token": p.sign(&claims, issue.sign_with_other_key),
                                "access_token": "access", "token_type": "Bearer",
                            })))
                        },
                    ),
                )
                .route(
                    "/userinfo",
                    get(|State(p): State<Arc<Provider>>| async move {
                        let mut info = serde_json::json!({ "sub": "owner" });
                        if let Some(groups) = &p.issue.lock().unwrap().userinfo_groups {
                            info["groups"] = serde_json::json!(groups);
                        }
                        Json(info)
                    }),
                )
                .with_state(provider.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        provider
    }

    pub fn config(provider: &Provider, group: Option<&str>) -> Config {
        Config {
            issuer: provider.issuer.clone(),
            client_id: "uguisu".into(),
            client_secret: "secret".into(),
            group: group.map(str::to_string),
            name: "Pocket ID".into(),
            redirect_uri: "https://archive.example/login/oidc/callback".into(),
        }
    }

    async fn sign_in(oidc: &Oidc, provider: &Provider) -> Result<String, Failure> {
        let (url, state) = oidc.begin().await.unwrap();
        assert!(url.contains("code_challenge_method=S256"));
        let (code, returned_state) = provider.authorize(&url);
        assert_eq!(returned_state, state);
        oidc.finish(
            Some(&state),
            Callback {
                code: Some(code),
                state: Some(state.clone()),
                error: None,
            },
        )
        .await
    }

    #[tokio::test]
    async fn a_sign_in_through_the_provider_succeeds() {
        let provider = start_provider().await;
        let oidc = Oidc::new(config(&provider, Some("admins"))).unwrap();
        assert_eq!(sign_in(&oidc, &provider).await.unwrap(), "owner");
    }

    #[tokio::test]
    async fn tokens_that_do_not_check_out_are_refused() {
        let provider = start_provider().await;
        let oidc = Oidc::new(config(&provider, Some("admins"))).unwrap();
        let cases: Vec<(&str, Issue)> = vec![
            (
                "another client",
                Issue {
                    audience: serde_json::json!("someone-else"),
                    ..Issue::default()
                },
            ),
            (
                "another nonce",
                Issue {
                    nonce: Some("replayed".into()),
                    ..Issue::default()
                },
            ),
            (
                "expired",
                Issue {
                    expires_in: -3600,
                    ..Issue::default()
                },
            ),
            (
                "another key",
                Issue {
                    sign_with_other_key: true,
                    ..Issue::default()
                },
            ),
            (
                "another issuer in the token",
                Issue {
                    token_issuer: Some("https://evil.example".into()),
                    ..Issue::default()
                },
            ),
        ];
        for (case, issue) in cases {
            *provider.issue.lock().unwrap() = issue;
            assert!(
                matches!(sign_in(&oidc, &provider).await, Err(Failure::Refused(_))),
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn a_provider_that_names_another_issuer_is_not_used() {
        let provider = start_provider().await;
        provider.issue.lock().unwrap().discovery_issuer = Some("https://evil.example".into());
        let oidc = Oidc::new(config(&provider, None)).unwrap();
        assert!(matches!(oidc.begin().await, Err(Failure::Unavailable(_))));
    }

    #[tokio::test]
    async fn only_rs256_signatures_are_accepted() {
        let provider = start_provider().await;
        let jwks: Jwks = reqwest::get(format!("{}/jwks", provider.issuer))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let payload = URL_SAFE_NO_PAD.encode(br#"{"iss":"x","sub":"owner"}"#);
        // A real RS256 token as the reference that the keys work …
        let good = provider.sign(&serde_json::json!({"sub": "owner"}), false);
        assert!(verify_id_token(&good, &jwks).is_ok());
        // … and tokens that ask for no signature or a shared secret.
        for header in [r#"{"alg":"none"}"#, r#"{"alg":"HS256","kid":"test"}"#] {
            let header = URL_SAFE_NO_PAD.encode(header);
            for token in [
                format!("{header}.{payload}."),
                format!("{header}.{payload}.c2ln"),
            ] {
                assert!(verify_id_token(&token, &jwks).is_err(), "{token}");
            }
        }
        // Not three parts.
        assert!(verify_id_token("a.b", &jwks).is_err());
    }

    #[tokio::test]
    async fn only_members_of_the_group_get_in() {
        let provider = start_provider().await;
        let oidc = Oidc::new(config(&provider, Some("admins"))).unwrap();
        for groups in [Some(vec!["users".to_string()]), Some(vec![])] {
            provider.issue.lock().unwrap().groups = groups;
            assert!(matches!(
                sign_in(&oidc, &provider).await,
                Err(Failure::NotAllowed)
            ));
        }
        // No groups in the token: the userinfo endpoint is asked.
        provider.issue.lock().unwrap().groups = None;
        provider.issue.lock().unwrap().userinfo_groups = Some(vec!["admins".into()]);
        assert!(sign_in(&oidc, &provider).await.is_ok());
        // A configured group with no claim anywhere is a refusal, never a pass.
        provider.issue.lock().unwrap().userinfo_groups = None;
        assert!(matches!(
            sign_in(&oidc, &provider).await,
            Err(Failure::NotAllowed)
        ));
        // Without a configured group, the provider alone decides.
        let open = Oidc::new(config(&provider, None)).unwrap();
        assert!(sign_in(&open, &provider).await.is_ok());
    }

    #[tokio::test]
    async fn the_state_is_tied_to_the_browser_and_used_once() {
        let provider = start_provider().await;
        let oidc = Oidc::new(config(&provider, None)).unwrap();
        let (url, state) = oidc.begin().await.unwrap();
        let (code, _) = provider.authorize(&url);
        let callback = |state: Option<&str>| Callback {
            code: Some(code.clone()),
            state: state.map(str::to_string),
            error: None,
        };
        // Another browser (no or another cookie), or no state at all.
        for (cookie, query) in [
            (None, Some(state.as_str())),
            (Some("other"), Some(state.as_str())),
            (Some(state.as_str()), None),
        ] {
            assert!(matches!(
                oidc.finish(cookie, callback(query)).await,
                Err(Failure::Refused(_))
            ));
        }
        // The right one works once …
        let (url, state) = oidc.begin().await.unwrap();
        let (code, _) = provider.authorize(&url);
        let good = || Callback {
            code: Some(code.clone()),
            state: Some(state.clone()),
            error: None,
        };
        assert!(oidc.finish(Some(&state), good()).await.is_ok());
        // … and never again.
        assert!(matches!(
            oidc.finish(Some(&state), good()).await,
            Err(Failure::Refused(_))
        ));
    }

    #[tokio::test]
    async fn an_unreachable_provider_is_reported_as_such() {
        let config = Config {
            issuer: "http://127.0.0.1:9".into(),
            client_id: "uguisu".into(),
            client_secret: "secret".into(),
            group: None,
            name: "Pocket ID".into(),
            redirect_uri: "https://archive.example/login/oidc/callback".into(),
        };
        let oidc = Oidc::new(config).unwrap();
        assert!(matches!(oidc.begin().await, Err(Failure::Unavailable(_))));
    }

    #[test]
    fn started_sign_ins_are_bounded() {
        let config = Config {
            issuer: "http://unused".into(),
            client_id: "c".into(),
            client_secret: "s".into(),
            group: None,
            name: "n".into(),
            redirect_uri: "r".into(),
        };
        let oidc = Oidc::new(config).unwrap();
        let started = Instant::now();
        for i in 0..PENDING_MAX + 10 {
            let entry = Pending {
                verifier: String::new(),
                nonce: String::new(),
                started: started + Duration::from_millis(i as u64),
            };
            oidc.remember(i.to_string(), entry);
        }
        let pending = oidc.pending.lock().unwrap();
        assert_eq!(pending.len(), PENDING_MAX);
        // The oldest went first.
        assert!(!pending.contains_key("0") && pending.contains_key(&(PENDING_MAX + 9).to_string()));
    }
}
