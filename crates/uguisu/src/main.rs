//! Uguisu – a self-hosted podcast archiver that re-publishes its archive as feeds.

mod auth;
mod i18n;
mod logbook;
mod oidc;
mod ui;
mod web;

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use uguisu_core::{Config, Uguisu};

#[derive(Parser)]
#[command(name = "uguisu", version, about)]
struct Cli {
    /// Directory for the database and the archive.
    #[arg(long, env = "UGUISU_DATA_DIR", default_value = "./data", global = true)]
    data_dir: PathBuf,

    /// Address the web interface listens on.
    #[arg(
        long,
        env = "UGUISU_LISTEN",
        default_value = "0.0.0.0:8484",
        global = true
    )]
    listen: SocketAddr,

    /// Public URL of this instance, e.g. https://podcasts.example.org. Used in published feeds.
    /// When unset it is derived from each request.
    #[arg(long, env = "UGUISU_BASE_URL", global = true)]
    base_url: Option<String>,

    /// Minutes between checks of each source feed.
    #[arg(
        long,
        env = "UGUISU_REFRESH_MINUTES",
        default_value_t = 60,
        global = true
    )]
    refresh_minutes: u64,

    /// Number of simultaneous media downloads.
    #[arg(
        long,
        env = "UGUISU_DOWNLOAD_CONCURRENCY",
        default_value_t = 2,
        global = true
    )]
    download_concurrency: usize,

    /// Every archived file is re-hashed at least once in this many days. 0 turns the automatic
    /// integrity check off; `uguisu verify` still checks everything on demand.
    #[arg(long, env = "UGUISU_VERIFY_DAYS", default_value_t = 30, global = true)]
    verify_days: u64,

    /// Downloads stop while less than this many gigabytes are free on the archive's disk, so
    /// that the database and feed snapshots always have room. 0 turns the check off.
    #[arg(long, env = "UGUISU_MIN_FREE_GB", default_value_t = 1, global = true)]
    min_free_gb: u64,

    /// Number of daily copies of the database kept in `backups/` inside the data directory.
    /// 0 turns the copies off.
    #[arg(long, env = "UGUISU_BACKUPS", default_value_t = 7, global = true)]
    backups: usize,

    /// Address that is told about damaged files and feeds that keep failing: a JSON document
    /// sent by HTTP POST. The address may contain a secret; it is never shown or logged.
    #[arg(
        long,
        env = "UGUISU_WEBHOOK_URL",
        global = true,
        hide_env_values = true
    )]
    webhook_url: Option<String>,

    /// Allow fetching feeds and media from loopback and private addresses.
    #[arg(long, env = "UGUISU_ALLOW_PRIVATE_NETWORKS", global = true)]
    allow_private_networks: bool,

    /// Sign in through this OpenID Connect provider as well, e.g. `https://id.example.org`
    /// (Pocket ID, Authelia, Keycloak, ...). Needs `UGUISU_BASE_URL`, a client ID and a file
    /// with the client secret. The password keeps working.
    #[arg(long, env = "UGUISU_OIDC_ISSUER", global = true)]
    oidc_issuer: Option<String>,

    /// Client ID registered with the provider.
    #[arg(long, env = "UGUISU_OIDC_CLIENT_ID", global = true)]
    oidc_client_id: Option<String>,

    /// File holding the client secret, for example a Docker secret.
    #[arg(long, env = "UGUISU_OIDC_CLIENT_SECRET_FILE", global = true)]
    oidc_client_secret_file: Option<PathBuf>,

    /// Only accounts in this group of the provider may sign in (read from the `groups` claim).
    #[arg(long, env = "UGUISU_OIDC_GROUP", global = true)]
    oidc_group: Option<String>,

    /// Name of the provider on the sign-in button. Default: the provider's host name.
    #[arg(long, env = "UGUISU_OIDC_NAME", global = true)]
    oidc_name: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the archiver and its web interface (default).
    Serve,
    /// Re-hash every archived file and report damaged or missing ones.
    Verify,
    /// Rebuild the database from the archive on disk. Needs an empty database: stop Uguisu and
    /// move `uguisu.db` away first.
    Reindex,
    /// Take media files that are already on disk into the archive of a podcast. Files are
    /// matched to episodes by file name or title and copied; the directory is left as it is.
    Import {
        /// Directory with the media files; subdirectories are included.
        directory: PathBuf,
        /// Feed address of the podcast the files belong to. It is added if it is not archived yet.
        #[arg(long)]
        feed: String,
        /// Keep files that fit no episode of the feed as episodes of their own.
        #[arg(long)]
        keep_unmatched: bool,
    },
    /// Write a consistent copy of the database to `backups/` now, for example right before a
    /// backup of the data directory. Works while the server is running.
    Backup,
    /// Remove the password of the web interface and sign out every device. The next visit asks
    /// for a new password. For when the password is lost.
    ResetPassword,
    /// Ask the running instance whether it answers; exits with 0 if it does. Used by the
    /// container health check, where no other HTTP client is available.
    Healthcheck,
}

/// How long requests that are being answered get to finish after the signal to stop. A podcast
/// app may be in the middle of a file of hundreds of megabytes; it will ask again.
const STOP_GRACE: Duration = Duration::from_secs(3);

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("cannot start: {e}");
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(start());
    // Work on other threads is not waited for: re-hashing a large file to verify it can take
    // a long time, and nothing it does is lost by stopping. Downloads are continued from
    // their partial files at the next start.
    runtime.shutdown_timeout(Duration::from_millis(500));
    code
}

async fn start() -> ExitCode {
    // Logs go to stderr so that command output on stdout stays clean.
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;
    let console = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        // No colour codes in `docker logs` and log files.
        .with_ansi(std::io::stderr().is_terminal())
        .with_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn".into()),
        );
    tracing_subscriber::registry()
        .with(console)
        // The latest lines for the status page, whatever `RUST_LOG` says.
        .with(logbook::LogbookLayer(&logbook::LOGBOOK))
        .init();
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            tracing::error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode> {
    let mut cfg = Config::new(&cli.data_dir);
    cfg.allow_private_networks = cli.allow_private_networks;
    cfg.refresh_interval = Duration::from_secs(cli.refresh_minutes.max(1) * 60);
    cfg.download_concurrency = cli.download_concurrency.max(1);
    cfg.min_free_space = cli.min_free_gb.saturating_mul(1 << 30);
    cfg.backups = cli.backups;
    cfg.webhook_url = cli.webhook_url.clone().filter(|url| !url.trim().is_empty());
    cfg.verify_interval =
        (cli.verify_days > 0).then(|| Duration::from_secs(cli.verify_days * 24 * 3600));
    if matches!(cli.command, Some(Command::Healthcheck)) {
        return Ok(if healthcheck(cli.listen).await {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    let app = Uguisu::open(cfg).await.map_err(|error| {
        let denied = error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
        });
        if denied {
            error.context(format!(
                "the data directory {} is not writable for this process; in a container that \
                 runs as uid 65532, make a mounted directory writable with \
                 `chown 65532:65532 <directory>`",
                cli.data_dir.display()
            ))
        } else {
            error
        }
    })?;

    // Checked before the server starts: a half set-up sign-in is a mistake, not a fallback.
    let oidc = match cli.command {
        None | Some(Command::Serve) => oidc_from(&cli)?,
        Some(_) => None,
    };
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            // Before anything else writes: an upgrade may move files.
            app.upgrade_archive()
                .await
                .context("upgrading the archive failed; it is left as it was found")?;
            app.spawn_workers();
            let pool = app.pool().clone();
            let copier = app.clone();
            let base_url = cli
                .base_url
                .map(|u| u.trim_end_matches('/').to_string())
                .filter(|u| !u.is_empty());
            let router = web::router(web::AppState::new(app, base_url).with_oidc(oidc));
            let listener = tokio::net::TcpListener::bind(cli.listen)
                .await
                .with_context(|| format!("cannot listen on {}", cli.listen))?;
            tracing::info!("Uguisu is listening on http://{}", cli.listen);
            let (stop, stopping) = tokio::sync::watch::channel(false);
            tokio::spawn(async move {
                shutdown_signal().await;
                let _ = stop.send(true);
            });
            let mut asked = stopping.clone();
            let mut deadline = stopping;
            let server = axum::serve(listener, router).with_graceful_shutdown(async move {
                let _ = asked.wait_for(|stop| *stop).await;
            });
            tokio::select! {
                result = server => result?,
                _ = async {
                    let _ = deadline.wait_for(|stop| *stop).await;
                    tokio::time::sleep(STOP_GRACE).await;
                } => tracing::info!("requests still running were cut off"),
            }
            // A copy of the database as it is at the stop, so that the newest copy is never
            // older than the last run. Must not hold up the stop.
            if copier.config().backups > 0 {
                match tokio::time::timeout(Duration::from_secs(5), copier.backup_database()).await {
                    Ok(Ok(path)) => tracing::info!(file = %path.display(), "database copied"),
                    Ok(Err(e)) => tracing::warn!("copying the database at the stop failed: {e:#}"),
                    Err(_) => tracing::warn!("copying the database at the stop took too long"),
                }
            }
            drop(copier);
            // Leaves the database as one tidy file where nothing else is using it.
            let _ = tokio::time::timeout(Duration::from_secs(2), pool.close()).await;
            Ok(ExitCode::SUCCESS)
        }
        Command::Healthcheck => unreachable!("handled before the archive is opened"),
        Command::Import {
            directory,
            feed,
            keep_unmatched,
        } => {
            app.upgrade_archive()
                .await
                .context("upgrading the archive failed; it is left as it was found")?;
            let podcast_id = app.add_podcast(&feed).await?;
            let report = app
                .import_directory(podcast_id, &directory, keep_unmatched)
                .await?;
            for (file, episode) in &report.matched {
                println!("MATCHED  {file}  ->  {episode}");
            }
            for file in &report.added {
                println!("ADDED    {file}");
            }
            for file in &report.known {
                println!("KNOWN    {file}");
            }
            for (file, reason) in &report.skipped {
                println!("SKIPPED  {file}  ({reason})");
            }
            println!(
                "{} files matched to episodes, {} kept as episodes of their own, \
                 {} already archived, {} skipped",
                report.matched.len(),
                report.added.len(),
                report.known.len(),
                report.skipped.len()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Backup => {
            let path = app.backup_database().await?;
            println!("{}", path.display());
            Ok(ExitCode::SUCCESS)
        }
        Command::ResetPassword => {
            auth::reset_password(app.pool()).await?;
            println!("The password is removed. Open the web interface to choose a new one.");
            Ok(ExitCode::SUCCESS)
        }
        Command::Reindex => {
            let report = app.reindex().await?;
            for problem in &report.problems {
                println!("SKIPPED  {problem}");
            }
            println!(
                "{} podcasts, {} episodes and {} files indexed, {} entries skipped",
                report.podcasts,
                report.episodes,
                report.files,
                report.problems.len()
            );
            Ok(if report.problems.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Verify => {
            let report = app.verify().await?;
            for path in &report.corrupt {
                println!("CORRUPT  {path}");
            }
            for path in &report.missing {
                println!("MISSING  {path}");
            }
            println!(
                "{} files checked: {} intact, {} corrupt, {} missing",
                report.checked,
                report.ok,
                report.corrupt.len(),
                report.missing.len()
            );
            Ok(if report.ok == report.checked {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
    }
}

/// Requests `/healthz` from the instance listening on `listen`.
async fn healthcheck(listen: SocketAddr) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut target = listen;
    if target.ip().is_unspecified() {
        target.set_ip(match target {
            SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
            SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
        });
    }
    let request = async {
        let mut stream = tokio::net::TcpStream::connect(target).await?;
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        Ok::<_, std::io::Error>(response.starts_with(b"HTTP/1.1 200"))
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(5), request).await,
        Ok(Ok(true))
    )
}

/// Resolves on Ctrl-C or on SIGTERM, which is what `docker stop` sends.
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let terminate = async {
        match signal(SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    tracing::info!("shutting down");
}

/// The OpenID Connect sign-in, if it is set up; an error if it is set up only in part.
fn oidc_from(cli: &Cli) -> Result<Option<oidc::Oidc>> {
    let (issuer, client_id, secret_file) = match (
        &cli.oidc_issuer,
        &cli.oidc_client_id,
        &cli.oidc_client_secret_file,
    ) {
        (None, None, None) => return Ok(None),
        (Some(issuer), Some(client_id), Some(secret_file)) => (issuer, client_id, secret_file),
        _ => anyhow::bail!(
            "UGUISU_OIDC_ISSUER, UGUISU_OIDC_CLIENT_ID and UGUISU_OIDC_CLIENT_SECRET_FILE are \
             needed together"
        ),
    };
    let base_url = cli
        .base_url
        .as_deref()
        .map(|u| u.trim_end_matches('/'))
        .filter(|u| !u.is_empty())
        .context(
            "signing in through a provider needs UGUISU_BASE_URL: the address the \
                  provider sends the browser back to is built from it",
        )?;
    let issuer_url = reqwest::Url::parse(issuer).context("UGUISU_OIDC_ISSUER is not an address")?;
    anyhow::ensure!(
        issuer_url.scheme() == "https",
        "UGUISU_OIDC_ISSUER must be an https address"
    );
    let client_secret = std::fs::read_to_string(secret_file)
        .with_context(|| format!("cannot read {}", secret_file.display()))?
        .trim()
        .to_string();
    anyhow::ensure!(
        !client_secret.is_empty(),
        "{} is empty",
        secret_file.display()
    );
    let name = cli
        .oidc_name
        .clone()
        .or_else(|| issuer_url.host_str().map(str::to_string))
        .unwrap_or_else(|| "OpenID Connect".to_string());
    let oidc = oidc::Oidc::new(oidc::Config {
        issuer: issuer.trim_end_matches('/').to_string(),
        client_id: client_id.clone(),
        client_secret,
        group: cli.oidc_group.clone().filter(|g| !g.is_empty()),
        name,
        redirect_uri: format!("{base_url}/login/oidc/callback"),
    })?;
    tracing::info!(provider = %oidc.name(), "signing in through a provider is set up");
    Ok(Some(oidc))
}
