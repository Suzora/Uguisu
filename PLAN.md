# Uguisu – project plan

This is the plan from the current state to the finished product. It says what is done, what
comes next and in which order, what will deliberately not be built, and how "finished" (1.0) is
measured. It is updated with every pull request that completes or changes an item.

Legend: `[x]` done · `[~]` in review · `[ ]` open · `[!]` blocked from outside

## 1. Goal and principles

Uguisu archives podcasts for the long term, keeps the archive verifiably intact, and publishes it
as ordinary RSS feeds. Playing episodes and tracking listening progress is the job of the podcast
app that subscribes to those feeds.

Principles every decision is measured against:

- **Faithful to the source.** Feeds are kept byte for byte; episodes are published as their
  original `<item>` elements.
- **Nothing disappears silently.** What a publisher removes or replaces stays in the archive and
  is marked.
- **Readable without Uguisu.** The database is only an index. The files on disk explain
  themselves.
- **Verifiable.** Every archived file has a BLAKE3 checksum and is re-checked regularly.
- **Small surface.** One user, one web interface, one way to run it: the container image.

### Non-goals

- A player, playback queues, or syncing of listening progress.
- Native apps or clients, and standalone programs for Windows, Linux or Android.
- Multiple user accounts.
- Recommendations, ratings or other social features.

## 2. Releases

What each release brought is in `CHANGELOG.md`; this plan follows the topics, not the version
numbers.

| Version | State |
| --- | --- |
| 0.3.0 | The code under this number; no image was published. |
| 0.4.0 | First published container image (`ghcr.io/suzora/uguisu`), x86-64 and ARM64. |
| 0.5.0 | Released 2026-12-04: archive format 5 (names for people), the best offered file, copies of the database on demand and at the stop, forms over plain `http`, fixes from the first test on a real machine. |
| 0.6.0 | Released 2026-12-07: signing in through an OpenID Connect provider (Pocket ID and others) besides the password; `serde_json` security update. |
| 0.6.1 | Released 2026-12-07: look at a podcast before archiving it; pictures of fyyd search results. |
| 0.7.0 | Live status page; regular checks of five kinds with their own intervals; an archive that is not mounted is no longer taken for a lost one. |
| 0.8.0 | Only if the interface review (4.2) changes the archive, the addresses, the command line or the webhook documents: the release that carries those changes before they are frozen. |
| 1.0.0 | Interface frozen, every item of section 4 done or struck. |

## 3. What is done

### Foundation

- [x] Rust workspace: `uguisu-core` (archive engine) and `uguisu` (server).
- [x] Self-describing archive on disk, SQLite as index.
- [x] Byte-exact snapshots of every distinct version of a source feed.
- [x] Episode revisions, keyed by a hash over the whole `<item>`.
- [x] Episodes removed from a feed are kept and marked.
- [x] BLAKE3 checksums, `uguisu verify`, and automatic background verification.
- [x] Regular checks of several kinds with intervals of their own: presence and size, database and
      its newest copy, descriptive files, unknown files, checksums. They report and never rewrite;
      an archive that is not mounted is reported as such and marks nothing as lost.
- [x] Optional versions of replaced media files, per podcast.
- [x] Attachments: transcripts, chapter files, episode images.
- [x] Published feeds behind a secret token, with range requests.
- [x] Search in iTunes and fyyd; adding by feed address; OPML import and export.
- [x] Protection against requests to private networks.
- [x] Login with one account (Argon2, server-side sessions, CSRF check, CSP).
- [x] Container image with health check; CI (format, lints, tests, `cargo deny`, `typos`, image).
- [x] Release workflow for the image; its dry run passes. Publishing itself runs for the first
      time with the first version tag.
- [x] Feeds split into pages (RFC 5005) are read to the last page.

### Ingestion

Everything a podcast offers ends up in the archive.

- [x] Paged and archived feeds (RFC 5005).
- [x] Archive the best file a feed offers (`podcast:alternateEnclosure`, `media:content`,
      further Atom enclosures): highest bitrate, else largest size, same kind as the enclosure.
      Checked with a real feed (Podnews: MP3 128 kbit/s as enclosure, AAC 32 and Opus 12 as
      alternatives): the MP3 is archived, `episode.json` names it as the source.
- [x] Atom and RSS 1.0 as source formats. The published feed stays RSS 2.0. Checked with real
      feeds (the WordPress feeds of chaosradio.de): Atom with 99 entries, 39 of them with media,
      read with the same count, titles and dates, and the archived file had the size the feed
      gives. The RSS 1.0 feed was read correctly but carries no media; an RSS 1.0 feed with
      enclosures has not been found in the wild.
- [x] Find the feed when the user enters the address of a web page
      (`<link rel="alternate">`), instead of reporting an error.
- [x] Archive images embedded in show notes and point the published show notes at the copies.
- [x] Several transcripts per episode, in whatever formats the feed offers.
- [x] Resume interrupted downloads with range requests.
- [x] Be polite to sources: a pause between requests per host, respect `Retry-After`.
- [x] Feeds that need credentials (HTTP Basic, for example paid feeds). Credentials never appear
      in logs or published feeds. Checked against a server with Basic Auth: the episode is
      archived byte-identical, and the password is in no log line, no file of the archive and
      not in the published feed.
- [x] Verify the fyyd search from a real instance. Checked 2026-11-23: results appear in about
      0.5 s and can be archived from the result list.
- [x] Find out why single hosts answer 403 to media requests (seen with the BBC). It was the
      development environment: its network refuses plain `http` to that host. Over `https` the
      same file is served to Uguisu without complaint.

### A dependable archive

The promise "readable without Uguisu" is made good and tested.

- [x] Write down the archive format (`docs/ARCHIVE.md`) and give it a version number
      (`archive.json` in the archive root).
- [x] Close the gaps in the files on disk, part 1: `episode.json` lists the episode's files with
      their checksums and says whether the episode is still in the feed (archive format 2).
- [x] Close the gaps, part 2: earlier states of a feed entry per episode, and the settings and
      feed addresses per podcast.
- [x] `uguisu reindex`: rebuild the database completely from the archive on disk. Test: delete
      the database, reindex, the published feeds are identical.
- [x] `uguisu import <directory>`: take over an existing collection of files with its feed.
- [x] Repair: re-download a damaged file and keep the damaged copy until the new one is
      verified; show clearly when the source no longer offers the file.
- [x] Disk space: check the reserve before downloading, fail with a clear message instead of
      leaving half files.
- [x] Regular consistent backup of the database into the data directory.
- [x] Optional rules per podcast: archive only from a date on, or only new episodes. The
      default stays "everything".
- [x] Load test with a large archive: 100 podcasts with 500 episodes each, tiny media files,
      on a development machine. Library page query 0.19 s, one page of episodes 6 ms, publishing
      a feed of 500 episodes 32 ms, checking an unchanged feed 51 ms, verifying 50,000 files
      12 s, copying the database 0.5 s, rebuilding the index from the archive 19 s. Database
      4.5 KB per episode (223 MB), peak memory 67 MB. Adding a podcast costs about 1.2 s per
      500 episodes, spent on writing the files safely. Nothing here needs work before 1.0; the
      library query is the first candidate should archives grow much larger.

### Feeds for podcast apps

- [x] Conditional requests (ETag) and compression for published feeds. Caching the generated
      feed is dropped: building one takes about 30 ms for 500 episodes (see the load test).
- [x] Very large feeds: `?limit=N` on a feed address publishes only the newest N episodes.
- [x] Cover thumbnails for the web interface. Originals stay untouched in the archive.
- [x] One combined feed over all podcasts.
- [x] Access to removed episodes and earlier media versions. Removed episodes stay in the
      published feed (an option per podcast). Earlier versions of a media file each have an
      address of their own, linked from the episode page; they are not put into the feed,
      where an app would show them as duplicate episodes.
- [x] Validate generated feeds in the test suite.

### Web interface

- [x] Look at a podcast before archiving it: preview page from a search result or a feed
      address (picture, description, episodes, newest first), with the button to archive.
      Nothing is written until then.
- [x] Episode page: show notes, attachments, media versions, revisions with their differences.
- [x] History per podcast: feed snapshots, changes, errors.
- [x] Full-text search in the archive over titles and show notes (SQLite FTS5).
- [x] Full-text search over transcripts as well (WebVTT, SubRip, JSON, HTML, plain text).
      Of several transcripts of an episode the cleanest is indexed; transcripts downloaded side
      by side are indexed one at a time, so that this choice holds.
- [x] Overview: running, waiting and failed downloads, state of verification, disk usage.
- [x] Live status: the figures, the running downloads with their progress and the latest log
      lines renew themselves, every five seconds unless another interval (100 ms to 1 h) is
      chosen on the page.
- [x] Settings: change the password, sign out other devices.
- [x] Settings: defaults for new podcasts.
- [x] German and English, chosen in the settings. Error messages that come from feeds, servers
      and the archive engine stay in English.
- [x] Accessibility (keyboard, contrast, screen readers) and a layout for phones. Checked with
      axe-core at phone and desktop width, in the light and the dark colour scheme. A test with a
      real screen reader is still to be done by a person.

### Operation and security

- [x] Sign in through an OpenID Connect provider (Pocket ID and others) besides the password,
      optionally limited to one group. Authorization code flow with PKCE; RS256 ID tokens
      checked against the provider's keys with `ring` (a library depending on `rsa`, which has
      an advisory without a fix, was turned down).
- [x] Images for x86-64 and ARM64. Both are compiled on the build machine, the ARM one by
      cross-compiling; the finished ARM image is started once in an emulator before a release
      is published.
- [x] Automatic dependency updates and a scheduled `cargo deny` run.
- [x] Notifications about damaged files and feeds that keep failing, as a webhook that other
      services can be attached to (`UGUISU_WEBHOOK_URL`).
- [x] `uguisu reset-password` for a lost password.
- [x] Login: slow down repeated wrong passwords. (`Secure` cookies behind HTTPS were already
      in place.)
- [x] German interface checked in error and empty states (wrong password, invalid and
      unreachable feed, failed download, feed without episodes, empty search) on 2026-11-23;
      only messages from feeds, servers and the engine stay English, as documented.
- [x] Forms work over plain `http` in the home network (they were refused as cross-site until
      the referrer policy was changed from `no-referrer` to `same-origin`).
- [x] `SECURITY.md`: how to report a problem, what is protected and what is out of scope.
- [x] Security review (requests to private networks, paths, XML, headers). Found and fixed: a
      feed could exhaust memory through its own XML entities; IPv6 addresses that lead to
      private IPv4 addresses were let through; `reindex` followed file names out of the archive.
- [x] `compose.yaml` as the README describes it: builds, becomes healthy, shows the setup page.
- [x] Operations guide: reverse proxy examples, backup and restore, moving, upgrading. The
      Caddy and nginx examples were run in front of a real instance; the nginx one needed
      `$http_host` instead of `$host` for ports other than 443.
- [x] A fresh database copy on demand (`uguisu backup`) and at every stop, besides the daily
      one, so that a backup never holds a database older than the archive it belongs to.
- [x] Stopping: at most a few seconds, and safe in the middle of a download. Measured: under
      0.2 s when idle or downloading; a download interrupted by a stop or a kill is continued
      and ends byte-identical. Requests still running are cut off after three seconds.
      Measured again on the container (`docker stop`): 0.18 s idle, 0.17 s with a
      `download.part` on disk (the download finished after the restart, `verify` clean), 3.5 s
      with a client reading a media file slowly; exit code 0 each time.
- [x] Upgrade in place. Checked live: a data directory created and used with the 0.4.0 image
      (4 podcasts, 41 files) started with an image built from `main`: healthy, `verify` clean,
      feeds and the browser session unchanged.

### Format, documentation, releases

- [x] Names in the archive are for people (format 5): `<author> - <title>/`, media files in
      `episodes/` named by time and title, the rest in `metadata/<episode>/`. Existing archives
      are moved once at the start. Rehearsed on a copy of a real archive on a network share
      (3 podcasts, 486 episodes, 29 GB, CIFS): moved in 5.6 s, the web interface answered after
      8 s; `verify` 508 of 508 intact, `b3sum -c` without a failure, the three published feeds
      byte-identical before and after; a restart moves nothing again; a database copy from
      before the move put back is brought along.
- [x] Migrations are tested from every released version: a real data directory written by
      each release is kept as a test fixture and must open, verify, publish and reindex with
      the current code. So far: 0.3.0 and 0.4.0.
- [x] Complete documentation: installation, operation, archive format, FAQ, legal notes.
- [x] `CHANGELOG.md`, `CONTRIBUTING.md`, versioning rules (SemVer).

## 4. The way to 1.0

Open work, in stages. Within a stage the items are in the order they are expected to be done;
stage 4.3 runs alongside the others. Items marked for a person need hardware, apps or eyes that
automated tests do not have; for those, the preparation is done here and the person only carries
the check out.

### 4.1 Release 0.5.0

Everything for 0.5.0 is merged; what is left is the release itself and what can only be checked
on a published image.

- [x] Merge the waiting dependency updates (anyhow, jiff, clap).
- [x] Tidy `CHANGELOG.md`: the "Unreleased" section had "Added" and "Changed" twice; merged them,
      and format 5 got its own "Upgrading" part, as 0.4.0 has.
- [~] Version 0.5.0: version in `Cargo.toml`, changelog section, tag `v0.5.0`. The release
      workflow publishes the image and the GitHub release.
- [~] Provenance and SBOM for released images, attached to the image in the registry. (A
      signature was considered and dropped.) Checked in the registry for 0.4.0: the provenance
      is complete; the SBOM listed only the base image's packages. From 0.5 the Rust libraries
      are embedded in the program for the SBOM to read. Built from `main` outside GitHub
      Actions (2026-11-23, `docker buildx`, `--sbom=true`): the SBOMs in `linux_amd64/` and
      `linux_arm64/` each list 239 Rust libraries, `tokio` among them, and the ARM64 binary is
      an aarch64 executable. Done when the SBOMs of the published 0.5.0 image list the Rust
      libraries for both architectures.
- [ ] Add the data directory of 0.5.0 to the upgrade test fixtures.
- [ ] Upgrade the maintainer's instance to 0.5.0 with the published image (format 5 move on the
      real archive). This starts the four weeks of 4.4.

### 4.2 Settle the interface, then freeze it

From 1.0 on, the archive, the feed and media addresses, the command line with its environment
variables and the webhook documents are a promise (`CONTRIBUTING.md`, "Versions"). Anything that
should still change has to change before that.

- [ ] Review the interface as a whole and write down what 1.0 promises: `docs/ARCHIVE.md`
      against what the code writes, the address scheme of feeds, media files, earlier versions
      and the combined feed (including `?limit=N`), every command and its exit codes, every
      environment variable, the fields of the webhook documents. Each finding is either fixed
      or recorded as deliberate.
- [ ] Decide on publishing very large feeds in pages (RFC 5005) before the freeze: either fix
      now the address the later pages would have, so that paging can come in a 1.x version
      without breaking anything, or strike the item. Input: the app checks in 4.3.
- [ ] A test that holds the format: a small archive written by the current code is compared
      with a stored copy of its layout and JSON fields, so that an unintended change of the
      archive format fails CI instead of slipping through.
- [ ] Document the webhook documents as part of the interface (fields, examples), as
      `docs/ARCHIVE.md` does for the archive.
- [ ] Archive format and feed addresses are frozen: `docs/ARCHIVE.md` and `CONTRIBUTING.md` say
      so, and later versions read 1.0 archives.

If this stage changes the archive, an address, the command line or the webhook documents, it
goes out as 0.8.0 and the four weeks of 4.4 start again from that release.

### 4.3 Checks by a person

These can start as soon as 0.5.0 is published.

- [ ] Write the test protocols (`docs/MANUAL-TESTS.md`): for each check the steps, what counts
      as passed, and a table to fill in. For apps: subscribe with the token address, number of
      episodes, playing and seeking (range requests), images, chapters and transcripts, removed
      episodes, the combined feed, `?limit=N`, an update after a new episode.
- [ ] Compatibility check with real apps – AntennaPod, PinePods, Apple Podcasts, Pocket Casts,
      gPodder – recorded in the table. Not checked with any app so far. (Needs a person with the
      apps.)
- [ ] Run the image on real ARM hardware (Raspberry Pi, ARM NAS or Apple Silicon): start, add a
      podcast, `verify`, stop and start; so far the ARM image is only started under emulation.
      (Needs a person with the hardware.)
- [ ] Test with a real screen reader (NVDA, VoiceOver, TalkBack) and on real phones. (Needs a
      person.)

### 4.4 Endurance and release

- [ ] A real instance runs for four weeks without data loss and without an open critical bug.
      The maintainer's instance, counted from its upgrade to 0.5.0 (or 0.6.0, see 4.2).
      "Critical" means: data lost or damaged, a security problem, or the instance unusable.
      Checked once a week: status page without failed verifications, a fresh database copy in
      `backups/`, no unexplained errors in the log.
- [ ] At the end of the four weeks, on a copy of that instance: delete the database, run
      `uguisu reindex`, and compare the published feeds with the originals.
- [ ] Version 1.0.0: changelog with upgrade notes, fixture for the upgrade test.

### Waiting for something from outside

- [!] Final logo and icons (`logo.webp`, `icon.webp`, `favicon.png`, the README). Deferred
      until the maintainer supplies the icon (2026-12-04); no work on logo or icons until then.
      The current logo stays provisional. When the icon arrives: replace the three files, check
      the favicon sizes and both colour schemes.
- [!] Podcast Index search. Needs an API key; registration is closed at the moment.

Uguisu is "finished" (1.0) when every item of this section is done or deliberately struck from
this plan, and the reindex test passes. The two waiting items count too: 1.0 waits for the icon
unless it is struck from this list.

## 5. After 1.0

Ideas without commitment:

- A second storage location or mirror (second directory, S3-compatible storage).
- Taking over libraries from PinePods or Audiobookshelf.
- Faster updates through Podping or WebSub.
- Archiving the podcast's web pages along with the episodes.
- Further versions of an episode besides the best one (other formats, video), as an option per
  podcast. These files can be large.
- Multiple users – only if a real need shows up.

## 6. How the work is done

- One topic per pull request: draft, green CI, then merged on the maintainer's word.
- Every feature comes with a test; every schema change is a migration.
- What could not be verified is named in the pull request.
- Dependencies need a licence allowed in `deny.toml`.

## 7. Risks and open questions

- **Legal.** Archiving and passing on content is only allowed where the user has the right to.
  The documentation must say so clearly.
- **Sources that block automated requests.** Can leave gaps in an archive; they must be visible.
  Seen in a run against six real feeds (2,404 episodes, all read correctly, transcripts in four
  formats archived): the media host of one publisher (`audio.buzzsprout.com`) answered 403 from
  the development environment. It does the same for an ordinary installation on a home
  connection (checked 2026-11-23, Buzzcast): the CloudFront in front of the host answers 403
  "Request blocked" to Uguisu and to plain `curl` alike, for `GET` and `HEAD`, over IPv4 and
  IPv6, while a browser on the same connection gets the file. The block therefore depends on
  the kind of client, not on the address. Uguisu keeps its own identifier; the failed downloads
  are visible on the status page.
- **Storage.** Archives grow without limit by design; the interface has to show the cost.
- **Directories.** No Podcast Index access. fyyd answered in 15 to 30 seconds earlier, in about
  0.5 seconds on 2026-11-23.
- **SQLite.** Fine for one user; confirmed by the load test (100 podcasts, 50,000 episodes).
