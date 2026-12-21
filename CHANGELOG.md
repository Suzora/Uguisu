# Changelog

What changed from release to release, for people who run Uguisu. The newest release is on top.
Versions follow [semantic versioning](CONTRIBUTING.md#versions).

## Unreleased

### Changed

- How often the status page renews itself can be chosen on the page: presets from 250 ms to one
  hour, or a custom value from 100 ms to one hour in ms, s, min or h. The default is now five
  seconds instead of three. The choice is kept in the database and survives restarts. The log
  keeps its scroll position when the page renews itself.

## 0.7.0

A live status page, and regular checks of the archive in five ways.

### Upgrading

Nothing to do: the archive, the addresses of feeds and media, the settings and the database stay
as they are. About a minute after the start the four new checks run once; after that each follows
its interval.

### Added

- The status page is live: it renews itself every three seconds and shows the running downloads
  with how far each has come, and the latest log lines of Uguisu (info and above, up to 100,
  newest first). The log lines are kept in memory since the start, independent of `RUST_LOG`.
- Regular checks of several kinds, each with its own interval (settings page) and a button to do
  it now: a quick check for missing and cut files (every day), the database and its newest copy
  (every week), the files that describe the archive (every week), unknown files in the archive
  (every month), and the checksum check there was before. The status page shows when each was
  done, when it is next due and what it found. Nothing in the archive is deleted or rewritten.
- Notifications `check.problems` and `check.failed`.

### Changed

- An interval for the checksum check chosen on the settings page takes the place of
  `UGUISU_VERIFY_DAYS`. Until one is saved there, the variable counts as before.

### Fixed

- An archive that is not there as a whole, such as a network share that is not mounted, is no
  longer taken for an archive whose files are all lost. Before, the checksum check marked them as
  missing and they were downloaded again. Checks and `uguisu verify` now stop with an error.
- Three log messages could contain the user name and password of a feed address: a feed that
  could not be added, a failed import and a failed attachment download. They are now left out.

## 0.6.1

A preview before archiving, and the pictures of fyyd search results.

### Upgrading

Nothing to do: the archive, the addresses of feeds and media, the settings and the database stay
as they are.

### Added

- A podcast can be looked at before it is archived: a click on the title of a search result,
  or "Look at it" next to a feed address, shows its picture, description, number of episodes
  and the list of episodes, with "Archive" right there. Looking writes nothing; a podcast in
  the archive already opens its own page.

### Fixed

- Search results from fyyd showed an empty box instead of the podcast's picture: fyyd's own
  copies of the pictures answer 403 to pages on other sites. The publisher's original is shown
  now, and the first letter of the title where there is none.

## 0.6.0

Signing in through an OpenID Connect provider such as Pocket ID, and a security update.

### Upgrading

Nothing to do: the archive, the addresses of feeds and media and the database stay as they are.
To sign in through a provider, see "Signing in through a provider" in the operations guide; it
needs `UGUISU_BASE_URL`.

### Added

- Signing in through an OpenID Connect provider such as Pocket ID, besides the password:
  `UGUISU_OIDC_ISSUER`, `UGUISU_OIDC_CLIENT_ID`, `UGUISU_OIDC_CLIENT_SECRET_FILE`, optionally
  `UGUISU_OIDC_GROUP` to admit only one group and `UGUISU_OIDC_NAME` for the button. Needs
  `UGUISU_BASE_URL`. The password keeps working, also while the provider is down. No new
  library: tokens are checked with `ring`, which Uguisu already uses for TLS.

### Fixed

- `serde_json` is updated to 1.0.157 because of two security advisories. One of them
  (RUSTSEC-2026-0650) applies: a transcript in JSON from a feed is parsed as a JSON value, and
  a prepared one could overflow the stack and crash the program. The other
  (RUSTSEC-2026-0649, `RawValue`) concerns a function Uguisu does not use.

## 0.5.0

The archive is now named for people (archive format 5). **Back up the data directory before
upgrading**: the archive is moved at the first start, and 0.4.0 cannot open it afterwards.

### Added

- `uguisu backup` writes a copy of the database to `backups/` on demand, also while the server
  runs, and a copy is made at every stop. Before, copies were made once a day only, so a backup
  taken on the first day held the empty database from before the setup.
- When a feed offers an episode in several qualities (Podcasting 2.0 `alternateEnclosure`,
  Media RSS `media:content`, several Atom enclosures), the best one of the same kind is
  archived and published: the highest bitrate, or failing that the largest file. Audio stays
  audio. Episodes already archived are not fetched again because of this.
- The operations guide shows how to send notifications to ntfy as readable messages, using
  ntfy's templates instead of an adapter.

### Changed

- German: the status page says "Werden geladen" instead of the clumsy "Laden gerade".
- **The archive is named for people (archive format 5).** A podcast's directory is now
  `<author> - <title>`, and its media files lie together in `episodes/`, named by publication
  time and title (`2024-10-23 22.07 - Trailer.mp3`), so that they sort in order. Everything else
  about an episode is in `metadata/<episode>/`. Titles keep their spelling; only characters that
  file systems or network shares forbid are left out.
- The episode page names the kinds of files in words ("Transcript", "Episode image") instead of
  internal labels, and a test notification that fails is shown as an error.
- Of several transcripts of an episode, the search indexes the one in the cleanest format
  (JSON, then WebVTT, then SubRip) instead of the first one listed, so that speaker names and
  time codes of a web-page transcript do not end up as search words.
- The `url` library is updated because of a security advisory: its function `Url::origin()`
  could crash the program on a prepared address. Neither Uguisu nor the libraries through
  which it uses `url` call that function, so 0.4.0 is not known to be affected.

### Fixed

- Opened over plain `http` (an address in the home network, without a reverse proxy), every
  form was refused with "cross-site request refused", the first setup included. Browsers send
  no fetch metadata over `http`, and the referrer policy `no-referrer` made them hide the origin
  of the instance's own forms. The policy is now `same-origin`: other sites still learn nothing.
- When an episode has several transcripts, they are downloaded side by side, and the less
  clean one (a web page, for example) could end up in the search index instead of the WebVTT
  or JSON one, depending on which download finished last. Indexing now happens one transcript
  at a time. Seen as an intermittent test failure (4 of 300 runs).
- The nginx example in the operations guide passed `$host`, which drops the port: behind nginx
  on a port other than 443 the login was refused and feeds pointed to an address without the
  port. It now passes `$http_host`. Both proxy examples have now been run against an instance.
- The operations guide now says that the database copies in `backups/` are made once a day and
  can be up to a day old (on the first day: the empty database from before the setup), and how
  to back up a current database.
- The SBOM of a released image listed only the packages of the base image and none of the
  Rust libraries Uguisu is built from. The list of libraries is now written into the program,
  where the SBOM takes it from. The two extra scans of 0.4.0, which found no Rust libraries
  and made the SBOM 42 MB large, are gone.

### Upgrading

- An existing archive is moved once, at the first start of this version, before the web
  interface answers. Files are renamed, not copied. The published feeds keep their addresses.
- **This step cannot be undone by an older version**: 0.4.0 refuses to open a format 5
  archive. Back up the data directory before upgrading.

## 0.4.0

The first release published as a container image.

### Added

- The web interface in German; the language is chosen in the settings.
- Search in transcripts (WebVTT, SubRip, JSON, HTML, plain text), next to titles and show notes.
- Notifications to a webhook (`UGUISU_WEBHOOK_URL`) about damaged or missing files and about
  feeds that keep failing, with a test button in the settings.
- Settings for the options a new podcast starts with.
- A skip link, a marked current page and other improvements for keyboard and screen reader
  users; a layout for phones that no longer scrolls sideways.
- Provenance and an SBOM attached to released images.
- Earlier versions of a replaced media file can be downloaded from the episode page.

### Changed

- Stopping takes a few seconds at most: requests still being answered are cut off after three
  seconds instead of holding the process.
- Removing a podcast no longer rebuilds the whole search index.
- The ARM64 image is cross-compiled instead of built in an emulator.
- Password hashing moved to a new version of the Argon2 library. Existing passwords keep
  working.

### Fixed

- A feed could exhaust memory through XML entities it declared itself. Such feeds and OPML
  files are refused now.
- IPv6 addresses that lead to private IPv4 addresses (6to4, NAT64) were not recognised as
  private, so the protection against requests into the local network could be bypassed.
- `uguisu reindex` followed file names in a prepared archive out of the archive directory.

### Upgrading

- The search index is rebuilt once at the first start. On a large archive with many
  transcripts this takes a moment; searching works again when it is done.

## 0.3.0

The state of the code under this version number. No image was published for it; everything
listed here is part of 0.4.0.

### Archiving

- Source feeds in RSS 2.0, Atom and RSS 1.0; feeds split into pages (RFC 5005); the feed is
  found when the address of a podcast's web page is given.
- Every distinct version of a source feed is kept byte for byte. Episodes that are changed or
  removed by the publisher stay in the archive, with every earlier state of their feed entry.
- Media files, covers, transcripts, chapter files, episode images and images in show notes.
- Replaced media files can be kept as versions, per podcast.
- Interrupted downloads are continued; sources are asked politely (a pause per host,
  `Retry-After`); feeds with a password are supported and the password is never published.
- A start date per podcast: earlier episodes are listed, their files are not downloaded.
- Existing files are taken over with `uguisu import`.

### A dependable archive

- BLAKE3 checksums for every file, checked again regularly and on demand (`uguisu verify`).
  A damaged file is downloaded again and its damaged copy kept until the new one is verified.
- The archive on disk explains itself (`docs/ARCHIVE.md`, format 4); the database can be
  rebuilt from it with `uguisu reindex`.
- Daily copies of the database; a reserve of free disk space that downloads leave untouched.

### Feeds for podcast apps

- One feed per podcast behind a secret address, built from the original feed entries, with
  range requests, conditional requests and compression; `?limit=N` for a shorter feed.
- One feed over all podcasts.
- OPML import and export.

### Web interface

- Library, podcast and episode pages, the history of a source feed, a status page, full-text
  search over titles and show notes, settings.
- Search for podcasts in iTunes and fyyd.
- One account with an Argon2 password hash; repeated wrong passwords are slowed down;
  `uguisu reset-password` for a lost password.

### Running it

- A container image for x86-64 and ARM64 with a health check.
- An operations guide: HTTPS behind a reverse proxy, backup and restore, moving, upgrading.
