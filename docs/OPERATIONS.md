# Running Uguisu

This guide is for the person who keeps an Uguisu instance alive: where the data is, how to put
it behind HTTPS, how to back it up, move it and upgrade it.

## What lives where

Everything is in one data directory (`/data` in the container, `./data` with the provided
`compose.yaml`):

| Path | What it is | If it is lost |
| --- | --- | --- |
| `archive/` | The archive: feeds, episodes, media, checksums | Gone. This is what to back up. |
| `uguisu.db` | Index of the archive, login, feed passwords | Rebuilt with `uguisu reindex`; login and feed passwords have to be entered again |
| `backups/` | Daily copies of `uguisu.db` | Nothing, they are copies |
| `cache/` | Reduced covers for the web interface | Nothing, made again when needed |

The format of `archive/` is described in [ARCHIVE.md](ARCHIVE.md).

## HTTPS and a reverse proxy

Uguisu speaks plain HTTP on port 8484. If the instance is reachable from outside a network you
trust, put a reverse proxy with HTTPS in front of it and set `UGUISU_BASE_URL` to the public
address, for example `https://podcasts.example.org`. That address is written into the published
feeds, and with `https` the login cookie is only sent over encrypted connections.

Published feeds and media files need no login – podcast apps cannot log in – so the proxy must
not put its own password in front of `/feed/` and `/media/`. Media files are requested in ranges
when someone seeks; the proxy has to pass `Range` requests through, which the examples below do.

Caddy:

```text
podcasts.example.org {
    reverse_proxy localhost:8484
}
```

nginx (inside a `server` block that already handles TLS):

```nginx
location / {
    proxy_pass http://127.0.0.1:8484;
    proxy_set_header Host $http_host;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_buffering off;
}
```

Both examples were run in front of an Uguisu instance (Caddy 2.11 and nginx 1.30 in Docker): login,
published feeds, media files and range requests work through them, with and without
`UGUISU_BASE_URL`. The nginx example passes `$http_host` rather than `$host` on purpose: `$host`
drops the port, so on any port other than 443 the feeds would point to the wrong address and
the login would be refused.

## Backup

Back up the data directory. What matters is `archive/`; including the rest makes a restore
quicker.

- The archive consists of ordinary files that are written once and then left alone, so any file
  backup tool works, also while Uguisu is running. A file that is still being downloaded has a
  name ending in `.part` and can be left out.
- Do not copy `uguisu.db` itself while Uguisu is running; a database copied in the middle of a
  write can be unusable. The copies in `backups/` are made for this: each is a complete database
  from one moment.
- Copies are made once a day, every time Uguisu stops, and on demand. Right before a backup of
  the data directory, make one that is current:

  ```bash
  docker compose exec uguisu uguisu backup
  ```

  It prints the name of the copy. `UGUISU_BACKUPS` (7 by default) is how many are kept.
- After restoring, run `uguisu verify`. It compares every file with its checksum and tells you
  whether the backup was complete.

To check a backup without Uguisu at all, use the checksum files in the archive:

```bash
find archive -name '*.blake3' -execdir b3sum -c {} \;
```

## Restore

1. Put the data directory back.
2. If `uguisu.db` is missing or does not open, take the newest file from `backups/` and put it in
   its place as `uguisu.db`.
3. If there is no usable copy either, start from the archive alone: `uguisu reindex` rebuilds the
   database. The published feeds keep their addresses. The login is set anew at the first visit,
   and passwords of protected feeds have to be entered again.
4. Run `uguisu verify`.

With Docker, commands other than the server are run like this (stop the service first for
`reindex`):

```bash
docker compose run --rm uguisu reindex
```

```bash
docker compose run --rm uguisu verify
```

## Moving to another machine

Stop Uguisu, copy the data directory, start Uguisu on the new machine with the same
`UGUISU_BASE_URL`. If the public address changes, set the new one: the feed addresses change
with it, and the podcast apps have to be given the new addresses (the OPML export on the library
page lists them all).

The container runs as user 65532. After copying, the data directory has to belong to that user
again:

```bash
sudo chown -R 65532:65532 data
```

## Stopping

`docker stop` is safe at any moment. Uguisu stops within a few seconds:

- Requests that are being answered get three seconds to finish; a podcast app in the middle of
  a large file is cut off and asks again later.
- A download that is under way stays on disk as `download.part` and is continued from there at
  the next start, as long as the source still offers the same file.
- A verification that is under way is abandoned and done again when it is next due.

The same holds when the process is killed or the machine loses power: files are written under
another name and moved into place only when they are complete, and the database is a SQLite
database in WAL mode.

## Checking what an image contains and where it comes from

Released images carry two attachments in the registry:

- a **provenance** record: the repository, the commit and the workflow that built the image,
  and the steps of the build;
- an **SBOM** (software bill of materials): the packages in the image and, from version 0.5
  on, the Rust libraries the program is built from. (In 0.4.0 the SBOM lists only the
  packages of the base image.)

Both can be read without pulling the image:

```sh
docker buildx imagetools inspect ghcr.io/suzora/uguisu:<version> --format '{{ json .Provenance }}'
docker buildx imagetools inspect ghcr.io/suzora/uguisu:<version> --format '{{ json .SBOM }}'
```

The list of Rust libraries is also written into the program itself, so it can be read from
any copy of it, for example with [`cargo audit bin`](https://crates.io/crates/cargo-audit).

The records are made by the build itself and stored next to the image. They are not signed:
they tell you what the registry holds, and are as trustworthy as the registry and the
project's GitHub account.

## Upgrading

Pull or build the new image and restart. The database is migrated at the start, and an archive
in an older format is brought up to date. Going back to an older version after that is not
supported: an older Uguisu refuses an archive in a newer format rather than risk damaging it.
**Back up the data directory before an upgrade** if you want a way back.

The step to archive format 5 renames every podcast directory and media file (see
[ARCHIVE.md](ARCHIVE.md)). It runs once, before the web interface answers; for a large archive
on a network share this can take a while, and the health check reports the container as
starting meanwhile. Nothing is copied, so it needs no extra space. If it is interrupted, the
next start finishes it. A database copy from before the move (from `backups/`, or a restored
container whose archive lies elsewhere) can be put back afterwards: it is brought along to the
moved archive at the next start, and a fresh copy is made right after.

If the image tag follows `latest` and updates run automatically, the move happens at the first
update after the release, unattended.

## Keeping an eye on it

- The **Status** page of the web interface shows failed downloads, feeds that could not be
  checked, damaged files and free disk space.
- `docker ps` shows whether the instance answers (health check).
- `uguisu verify` exits with a non-zero status if any file is damaged or missing, so it can be
  run from cron and its result mailed or monitored.
- Downloads stop while less than `UGUISU_MIN_FREE_GB` (1 by default) is free on the disk.

### Regular checks

Uguisu checks its archive by itself. The settings page has the interval of each check and a button
to do it at once; the status page shows the results.

| Check | Looks at | Unless set otherwise |
| --- | --- | --- |
| Quick check (`files`) | Is every archived file there, with the right size? Contents are read only where something is wrong | every day |
| Database (`database`) | SQLite's integrity check of `uguisu.db` and of the newest copy in `backups/` | every week |
| Descriptive files (`records`) | Are `episode.json`, `item.xml`, checksum files, feed snapshots and the like there, and do they match the database? `uguisu reindex` depends on them | every week |
| Unknown files (`unknown`) | Files and directories in the archive that Uguisu does not know, and partial files older than a week | every month |
| Checksums (`content`) | Reads every file in full and compares it with its checksum, 25 files at a time, so that each file is read once per interval | `UGUISU_VERIFY_DAYS` (30 days) |

Damaged or missing files are downloaded again while the source offers them. Everything else is only
reported: a check never deletes or rewrites a file. Files changed within the last hour are not
reported as unknown. A podcast that was removed while its files were kept shows up as one unknown
directory.

If the archive as a whole is not there, as when a network share is not mounted, the checks say so
and mark nothing as missing. They try again after an hour.

### Notifications

Set `UGUISU_WEBHOOK_URL` to an address, and Uguisu sends it a JSON document by HTTP POST when
something needs attention. Any service that accepts such a request can turn it into a message:
ntfy, Gotify, Home Assistant, a chat webhook behind a small adapter, or a script of your own.

| `event` | When | Further fields |
| --- | --- | --- |
| `archive.damaged` | A check found damaged or missing files | `damaged`, `missing` (counts), `damaged_files`, `missing_files` (at most 50 names each) |
| `check.problems` | The check `database`, `records` or `unknown` found something; sent again only when the findings change | `check`, `problems` (count), `findings` (at most 50) |
| `check.failed` | A check could not be done, for example because the archive is not mounted; sent once until it works again | `check`, `error` |
| `feed.failing` | Fetching a feed failed three times in a row; sent once | `podcast` (`id`, `title`, `feed`), `error` |
| `feed.recovered` | A feed reported as failing works again | `podcast` |
| `test` | "Send a test notification" on the settings page | none |

Every document also has `time` (UTC), `software` and `text`, a sentence a person can read:

```json
{
  "event": "feed.failing",
  "time": "2026-11-21T12:00:00Z",
  "software": "uguisu 0.6.1",
  "text": "The feed of \"Example\" has failed 3 times in a row: the feed is not valid XML",
  "podcast": { "id": 4, "title": "Example", "feed": "https://example.org/feed.xml" },
  "error": "the feed is not valid XML"
}
```

Good to know:

- The address is yours to choose and may point into your own network; the protection against
  private addresses that applies to feeds does not apply to it. It may contain a secret and
  is never shown or logged; the settings page names only its host.
- A notification is tried once, with ten seconds to answer, and redirects are not followed.
  If the receiver is down, the failure is logged and the notification is lost. The status page
  still shows the problem.
- Any answer with a 2xx status counts as delivered.

With ntfy, posting to a topic address shows the JSON document as it is. ntfy's templates turn
it into a readable message without an adapter (checked with ntfy 2.38):

```text
UGUISU_WEBHOOK_URL=https://ntfy.example.org/uguisu?tpl=yes&t=Uguisu&m={{.text}}
```

Both this form and the percent-encoded one (`m=%7B%7B.text%7D%7D`) were checked. In a shell,
put the value in quotes.

## Signing in through a provider (OpenID Connect)

Besides its password, Uguisu can let you sign in through an OpenID Connect provider such as
Pocket ID, Authelia, Authentik or Keycloak. The sign-in page then shows a button for the
provider; the password keeps working, for when the provider is down.

1. Register a client with the provider: a confidential client (with a secret), callback address
   `<UGUISU_BASE_URL>/login/oidc/callback`, scopes `openid profile email`, and `groups` if you
   want to limit who may sign in.
2. Put the client secret into a file the container can read. The container runs as user
   65532, so the file has to belong to it:

   ```bash
   sudo install -m 600 -o 65532 -g 65532 /dev/null /srv/uguisu/oidc-secret
   # then write the secret into it, and mount it read-only (below)
   ```

   If Uguisu cannot read the file it does not start, and a container set to restart keeps
   trying.
3. Set:

```yaml
services:
  uguisu:
    environment:
      UGUISU_BASE_URL: "https://podcasts.example.org"
      UGUISU_OIDC_ISSUER: "https://id.example.org"
      UGUISU_OIDC_CLIENT_ID: "uguisu"
      UGUISU_OIDC_CLIENT_SECRET_FILE: "/run/secrets/oidc"
      UGUISU_OIDC_GROUP: "admins"        # optional
      UGUISU_OIDC_NAME: "Pocket ID"      # optional, the text on the button
    volumes:
      - /srv/uguisu/oidc-secret:/run/secrets/oidc:ro
```

Good to know:

- Uguisu does not start if only part of this is set, or without `UGUISU_BASE_URL`; the callback
  address is built from it, never from the request.
- The provider is asked for its addresses and keys at every sign-in, so Uguisu starts and the
  password works while the provider is down.
- ID tokens must be signed with RS256 (what Pocket ID and most providers use). The issuer, the
  client, the expiry and the nonce are checked; the code exchange uses PKCE.
- With `UGUISU_OIDC_GROUP`, the account must have that group in the `groups` claim of the ID
  token or of the userinfo answer. Without it, the provider alone decides who may sign in, so
  limit the client there.
- A session lasts 30 days like one started with the password. It is not checked against the
  provider again; to end all sessions, use "Sign out all other devices" in the settings or
  change the password.

## Lost password

```bash
docker compose exec uguisu /usr/local/bin/uguisu reset-password
```

The next visit to the web interface asks for a new password.
