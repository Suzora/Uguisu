# Security

## Reporting a problem

Please do not describe a security problem in a public issue. Use **Report a vulnerability** on the
repository's Security tab (GitHub's private reporting). If that is not available to you, open an
issue that only says you have something to report, and a private way to continue will be arranged.

Helpful in a report: the version or commit, how Uguisu is run (Docker, reverse proxy), what you
did and what happened, and what you expected instead.

Uguisu is a small project without fixed response times. Reports are read, answered and, where
they hold up, fixed in the next release; the reporter is credited unless they prefer otherwise.

## Supported versions

Fixes go into the newest release. While Uguisu is below 1.0 there are no fixes for older
releases.

## What Uguisu protects, and how

- **The web interface** has one account. The password is stored as an Argon2 hash; sessions are
  random tokens of which only a hash is stored. State-changing requests are refused unless they
  come from the interface itself (`Sec-Fetch-Site` / `Origin`). Repeated wrong passwords are
  answered ever more slowly, up to a minute between attempts.
- **Signing in through an OpenID Connect provider** (optional) uses the authorization code flow
  with PKCE. A started sign-in is tied to the browser by a cookie, used once and forgotten
  after ten minutes; at most 64 are kept. ID tokens are accepted only with an RS256 signature
  by a key the provider publishes, for this client, unexpired and with the nonce of the
  sign-in. The callback address comes from `UGUISU_BASE_URL`, never from the request.
- **Published feeds and media** need no login, because podcast apps cannot log in. They are
  protected by a random 192-bit token in the address. Whoever knows a feed address can read that
  podcast's archive.
- **Fetching from the internet.** Feed and media addresses come from the user and from feeds.
  Uguisu refuses loopback, private and link-local addresses unless told otherwise, also after
  redirects and for names that resolve to such addresses. With an HTTP proxy configured the
  proxy resolves names, and this check covers only addresses written as numbers. IPv6 addresses
  that carry an IPv4 address inside (6to4, NAT64) are judged by that address.
- **Feeds are untrusted XML.** External entities are never loaded. A feed whose own entity
  declarations would expand to many times its size is refused; feeds, covers and attachments
  have size limits, and downloads stop before the disk reserve is used up.
- **Notifications** go to one address set by the operator when starting Uguisu, not through
  the web interface. They contain podcast titles, file names and error messages.
- **Archived content is untrusted.** Show notes are shown as text, never as HTML. Archived files
  are served with a policy that forbids scripts, and images are decoded with limits on size and
  memory.
- **Passwords of feeds** are kept in the database only and left out of the archive, of published
  feeds and of log messages.
- **The status page shows the latest log lines** to everyone who is signed in: up to 200 lines
  of Uguisu's own code at level info and above, kept in memory only. User names and passwords in
  addresses are removed once more before a line is kept. Lines of the libraries underneath are
  never shown, whatever `RUST_LOG` says.

## What is out of scope

- An attacker who can read the data directory or the database: they have the archive, the feed
  tokens and the feed passwords.
- Transport security: Uguisu speaks HTTP and expects a reverse proxy with HTTPS in front when it
  is reachable from outside a trusted network.
- Denial of service by someone who is already logged in.
- A wrong public address when none is configured: without `UGUISU_BASE_URL` the addresses in
  published feeds follow the `Host` and `X-Forwarded-*` headers of each request. Set
  `UGUISU_BASE_URL` wherever requests can reach Uguisu with headers you do not control.
