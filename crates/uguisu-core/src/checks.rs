//! The regular checks of the archive and its database.
//!
//! Each [`CheckKind`] has its own interval, chosen on the settings page. One runner does what is
//! due, one check at a time, the cheapest first. Checks never delete or rewrite anything in the
//! archive; what they can lead to is a damaged or missing file being downloaded again.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use sqlx::ConnectOptions;
use sqlx::sqlite::SqliteConnectOptions;

use crate::archive;
use crate::db;
use crate::service::{Files, Uguisu, revision_file_name};
use crate::util::now;

/// Under this name the chosen intervals are stored, in the database and the archive.
const SCHEDULE_KEY: &str = "checks";
/// A result keeps at most this many findings; the count is always complete.
const MAX_FINDINGS: usize = 50;
/// A check that could not be done is tried again after this many seconds.
const RETRY_AFTER: i64 = 3600;
const DAY: i64 = 24 * 3600;
/// Files per step of the checksum check. Small steps keep the disk free for other work.
const CONTENT_BATCH: i64 = 25;
/// How many files are looked for before the archive counts as absent.
const PRESENCE_SAMPLE: i64 = 20;
/// From this many files on, all of them missing means an absent archive, not lost files.
const PRESENCE_MINIMUM: usize = 5;
/// The unknown-files check passes over what changed this recently: it may be work in progress.
const SETTLED_AFTER: Duration = Duration::from_secs(3600);
/// Partial files are left for continuing a download; after this time nobody will.
const ABANDONED_AFTER: Duration = Duration::from_secs(7 * 24 * 3600);

/// Intervals in days that can be chosen; `0` is off.
pub const INTERVALS: [u32; 8] = [0, 1, 7, 14, 30, 90, 180, 365];

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum CheckKind {
    /// Every archived file is there and has its size.
    Files,
    /// The database and its newest copy are sound.
    Database,
    /// The files that describe the archive are there and agree with the database.
    Records,
    /// Files in the archive that Uguisu does not know.
    Unknown,
    /// Every archived file still has its checksum.
    Content,
}

impl CheckKind {
    /// In the order they are done when several are due: the cheapest first.
    pub const ALL: [CheckKind; 5] = [
        CheckKind::Files,
        CheckKind::Database,
        CheckKind::Records,
        CheckKind::Unknown,
        CheckKind::Content,
    ];

    /// The name in settings, addresses and notifications.
    pub fn key(self) -> &'static str {
        match self {
            CheckKind::Files => "files",
            CheckKind::Database => "database",
            CheckKind::Records => "records",
            CheckKind::Unknown => "unknown",
            CheckKind::Content => "content",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.key() == key)
    }

    fn result_key(self) -> String {
        format!("check_result_{}", self.key())
    }
}

/// How often each check is done, in days; `0` is off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckSchedule(BTreeMap<CheckKind, u32>);

impl CheckSchedule {
    pub fn days(&self, kind: CheckKind) -> u32 {
        self.0.get(&kind).copied().unwrap_or(0)
    }

    pub fn set(&mut self, kind: CheckKind, days: u32) {
        self.0.insert(kind, days);
    }
}

/// What a check led to the last time.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CheckResult {
    pub finished_at: i64,
    /// How many files (or databases) were looked at.
    pub checked: u64,
    pub problems: u64,
    /// The first findings, as sentences or paths.
    pub findings: Vec<String>,
    /// Why the check could not be done.
    pub error: Option<String>,
}

impl CheckResult {
    fn of(checked: u64, mut findings: Vec<String>) -> Self {
        let problems = findings.len() as u64;
        findings.truncate(MAX_FINDINGS);
        Self {
            finished_at: now(),
            checked,
            problems,
            findings,
            error: None,
        }
    }
}

/// A check as the status page shows it.
#[derive(Debug, Clone)]
pub struct CheckState {
    pub kind: CheckKind,
    pub days: u32,
    /// Being done now, or waiting for another check to finish.
    pub running: bool,
    pub last: Option<CheckResult>,
    /// When the check is next done. The checksum check has no such date: it works through the
    /// archive in small steps.
    pub next_at: Option<i64>,
}

/// When a check is next done; `None` when it is off. Never done means now.
fn next_at(last: Option<&CheckResult>, days: u32) -> Option<i64> {
    if days == 0 {
        return None;
    }
    Some(match last {
        None => 0,
        Some(last) if last.error.is_some() => last.finished_at + RETRY_AFTER,
        Some(last) => last.finished_at + i64::from(days) * DAY,
    })
}

#[derive(Default)]
pub(crate) struct Checks {
    /// Held by the check that is being done.
    gate: tokio::sync::Mutex<()>,
    /// Checks being done or waiting for the gate.
    active: Mutex<BTreeSet<CheckKind>>,
}

impl Uguisu {
    // ── Schedule and results ───────────────────────────────────────────────────────────────

    /// The chosen intervals. Until some are chosen, the checksum check follows
    /// [`crate::Config::verify_interval`] and the others their defaults.
    pub async fn check_schedule(&self) -> Result<CheckSchedule> {
        let stored = match db::get_setting(self.pool(), SCHEDULE_KEY).await? {
            Some(stored) => serde_json::from_str(&stored).unwrap_or_default(),
            // A rebuilt index finds them in the archive.
            None => self
                .installation_settings()
                .await
                .get(SCHEDULE_KEY)
                .cloned()
                .unwrap_or_default(),
        };
        let content = self.config().verify_interval.map_or(0, |interval| {
            interval.as_secs().div_ceil(DAY as u64).min(u32::MAX.into()) as u32
        });
        Ok(CheckSchedule(
            CheckKind::ALL
                .into_iter()
                .map(|kind| {
                    let chosen = stored[kind.key()]
                        .as_u64()
                        .and_then(|days| u32::try_from(days).ok());
                    let default = match kind {
                        CheckKind::Files => 1,
                        CheckKind::Database | CheckKind::Records => 7,
                        CheckKind::Unknown => 30,
                        CheckKind::Content => content,
                    };
                    (kind, chosen.unwrap_or(default))
                })
                .collect(),
        ))
    }

    pub async fn set_check_schedule(&self, schedule: &CheckSchedule) -> Result<()> {
        let value = serde_json::to_value(&schedule.0)?;
        self.write_installation_setting(SCHEDULE_KEY, value.clone())
            .await?;
        db::set_setting(self.pool(), SCHEDULE_KEY, &value.to_string()).await
    }

    async fn check_result(&self, kind: CheckKind) -> Result<Option<CheckResult>> {
        Ok(db::get_setting(self.pool(), &kind.result_key())
            .await?
            .and_then(|stored| serde_json::from_str(&stored).ok()))
    }

    /// Every check with its interval and its last result.
    pub async fn check_states(&self) -> Result<Vec<CheckState>> {
        let schedule = self.check_schedule().await?;
        let active = self.checks().active.lock().unwrap().clone();
        let mut states = Vec::with_capacity(CheckKind::ALL.len());
        for kind in CheckKind::ALL {
            let last = self.check_result(kind).await?;
            let days = schedule.days(kind);
            states.push(CheckState {
                kind,
                days,
                running: active.contains(&kind),
                next_at: next_at(last.as_ref(), days).filter(|_| kind != CheckKind::Content),
                last,
            });
        }
        Ok(states)
    }

    // ── Doing them ─────────────────────────────────────────────────────────────────────────

    /// Does every check that is due. The checksum check does one step; `true` means that more
    /// files are waiting for it.
    pub(crate) async fn run_due_checks(&self) -> Result<bool> {
        let schedule = self.check_schedule().await?;
        for kind in CheckKind::ALL {
            let last = self.check_result(kind).await?;
            let days = schedule.days(kind);
            if kind == CheckKind::Content {
                // Its files are due one by one; only a failure makes the whole check wait.
                let waits = last.is_some_and(|last| {
                    last.error.is_some() && last.finished_at + RETRY_AFTER > now()
                });
                if days == 0 || waits {
                    continue;
                }
                let interval = Duration::from_secs(u64::from(days) * DAY as u64);
                let result = self.run_check(kind, Some(interval)).await;
                return Ok(result.checked == CONTENT_BATCH as u64);
            }
            if next_at(last.as_ref(), days).is_some_and(|due| due <= now()) {
                self.run_check(kind, None).await;
            }
        }
        Ok(false)
    }

    /// Starts a check in the background, unless it is already being done.
    pub fn start_check(&self, kind: CheckKind) {
        if self.checks().active.lock().unwrap().contains(&kind) {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move { this.run_check(kind, None).await });
    }

    /// Does a check in full, records its result and reports it.
    pub async fn check(&self, kind: CheckKind) -> CheckResult {
        self.run_check(kind, None).await
    }

    /// `step`: do only the next few files of the checksum check that were last checked longer
    /// ago than this.
    async fn run_check(&self, kind: CheckKind, step: Option<Duration>) -> CheckResult {
        // A step looks for work every minute; only whole checks are shown as running.
        let _active = step.is_none().then(|| Active::new(self.checks(), kind));
        let _one_at_a_time = self.checks().gate.lock().await;
        let outcome = match (kind, step) {
            (CheckKind::Files, _) => self.check_files().await,
            (CheckKind::Database, _) => self.check_database().await,
            (CheckKind::Records, _) => self.check_records().await,
            (CheckKind::Unknown, _) => self.unknown_files(SETTLED_AFTER).await,
            (CheckKind::Content, step) => {
                let report = match step {
                    Some(interval) => self.verify_due(interval, CONTENT_BATCH).await,
                    None => self.verify().await,
                };
                report.map(|report| {
                    let checked = report.checked;
                    CheckResult::of(checked, report.into_damaged())
                })
            }
        };
        let result = outcome.unwrap_or_else(|e| CheckResult {
            finished_at: now(),
            error: Some(format!("{e:#}")),
            ..CheckResult::default()
        });
        // A broken database can refuse this too; the check is reported all the same.
        let before = self.check_result(kind).await.ok().flatten();
        if step.is_some() && result.error.is_none() && result.checked == 0 {
            // Nothing was due. An earlier failure is over, the rest stays as it is.
            if before.as_ref().is_none_or(|before| before.error.is_none()) {
                return result;
            }
        }
        match &result.error {
            Some(error) => tracing::error!(check = kind.key(), "check not possible: {error}"),
            None if result.problems > 0 => tracing::warn!(
                check = kind.key(),
                checked = result.checked,
                problems = result.problems,
                "check finished with findings"
            ),
            None => tracing::info!(
                check = kind.key(),
                checked = result.checked,
                "check finished, all in order"
            ),
        }
        let stored = match serde_json::to_string(&result) {
            Ok(json) => db::set_setting(self.pool(), &kind.result_key(), &json).await,
            Err(e) => Err(e.into()),
        };
        if let Err(e) = stored {
            tracing::error!(check = kind.key(), "cannot record the result: {e:#}");
        }
        self.report_check(kind, before.as_ref(), &result).await;
        result
    }

    /// Notifies about a check that failed or found something, unless it did so the last time
    /// with the same outcome.
    async fn report_check(&self, kind: CheckKind, before: Option<&CheckResult>, now: &CheckResult) {
        if let Some(error) = &now.error {
            if before.is_none_or(|before| before.error.is_none()) {
                self.notify(
                    "check.failed",
                    format!("The check \"{}\" could not be done: {error}", kind.key()),
                    serde_json::json!({ "check": kind.key(), "error": error }),
                )
                .await;
            }
            return;
        }
        // Damaged and missing files are reported as `archive.damaged` where they are found.
        if matches!(kind, CheckKind::Files | CheckKind::Content) || now.problems == 0 {
            return;
        }
        let known = before.is_some_and(|before| {
            before.problems == now.problems && before.findings == now.findings
        });
        if !known {
            self.notify(
                "check.problems",
                format!("The check \"{}\" has {} findings", kind.key(), now.problems),
                serde_json::json!({
                    "check": kind.key(),
                    "problems": now.problems,
                    "findings": now.findings,
                }),
            )
            .await;
        }
    }

    // ── The checks ─────────────────────────────────────────────────────────────────────────

    /// Fails when the archive as a whole is not there, as when a network share is not mounted.
    /// Without this, an empty mount point would look like an archive whose every file is lost,
    /// and all of it would be downloaded again, onto the wrong disk.
    pub(crate) async fn ensure_archive_present(&self) -> Result<()> {
        const ABSENT: &str =
            "the archive is not where it should be; if it is on a network share, is it mounted?";
        tokio::fs::read(self.archive_path("archive.json"))
            .await
            .context(ABSENT)?;
        // The marker alone is not enough: it is written anew when Uguisu starts on an empty
        // directory.
        let sample: Vec<String> = sqlx::query_scalar(
            "SELECT path FROM media_files WHERE status = 'ok' ORDER BY RANDOM() LIMIT ?",
        )
        .bind(PRESENCE_SAMPLE)
        .fetch_all(self.pool())
        .await?;
        for path in &sample {
            if tokio::fs::try_exists(self.archive_path(path)).await? {
                return Ok(());
            }
        }
        if sample.len() >= PRESENCE_MINIMUM {
            bail!(ABSENT);
        }
        // With so few files they may really be lost, as long as a podcast's directory is there.
        let dirs: Vec<String> = sqlx::query_scalar("SELECT dir FROM podcasts")
            .fetch_all(self.pool())
            .await?;
        for dir in &dirs {
            if tokio::fs::try_exists(self.archive_path(dir)).await? {
                return Ok(());
            }
        }
        if !dirs.is_empty() {
            bail!(ABSENT);
        }
        Ok(())
    }

    /// Looks at presence and size only. What stands out is hashed, which records its state the
    /// same way as the checksum check does. Files without a finding keep the date of their last
    /// checksum check.
    async fn check_files(&self) -> Result<CheckResult> {
        self.ensure_archive_present().await?;
        type Row = (i64, String, Option<i64>, String);
        let media: Vec<Row> = sqlx::query_as(
            "SELECT id, path, size, status FROM media_files WHERE status IN ('ok', 'missing') \
             ORDER BY path",
        )
        .fetch_all(self.pool())
        .await?;
        let attachments: Vec<Row> = sqlx::query_as(
            "SELECT id, path, size, status FROM attachments \
             WHERE status IN ('ok', 'missing') AND path IS NOT NULL AND blake3 IS NOT NULL \
             ORDER BY path",
        )
        .fetch_all(self.pool())
        .await?;
        let checked = (media.len() + attachments.len()) as u64;
        let mut findings = Vec::new();
        for (table, rows) in [(Files::Media, media), (Files::Attachments, attachments)] {
            let root = self.archive_dir();
            let sized = tokio::task::spawn_blocking(move || -> Result<Vec<(Row, Option<u64>)>> {
                rows.into_iter()
                    .map(|row| {
                        let size = match std::fs::metadata(root.join(&row.1)) {
                            Ok(metadata) => Some(metadata.len()),
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                            Err(e) => {
                                return Err(e).with_context(|| format!("cannot read {}", row.1));
                            }
                        };
                        Ok((row, size))
                    })
                    .collect()
            })
            .await??;
            let mut suspects = Vec::new();
            for ((id, path, recorded, status), size) in sized {
                let intact = size.is_some()
                    && recorded.is_none_or(|recorded| size == u64::try_from(recorded).ok());
                match (status.as_str(), intact) {
                    ("ok", true) => {}
                    // Already flagged and waiting for its download.
                    ("missing", _) if size.is_none() => findings.push(path),
                    _ => {
                        // Read again: the file may have been replaced in the meantime.
                        let statement = match table {
                            Files::Media => "SELECT id, path, blake3 FROM media_files WHERE id = ?",
                            Files::Attachments => {
                                "SELECT id, path, blake3 FROM attachments \
                                 WHERE id = ? AND path IS NOT NULL AND blake3 IS NOT NULL"
                            }
                        };
                        let row: Option<(i64, String, String)> = sqlx::query_as(statement)
                            .bind(id)
                            .fetch_optional(self.pool())
                            .await?;
                        suspects.extend(row);
                    }
                }
            }
            findings.extend(self.verify_files(table, suspects).await?.into_damaged());
        }
        Ok(CheckResult::of(checked, findings))
    }

    /// SQLite's own check of the database in use and of its newest copy.
    async fn check_database(&self) -> Result<CheckResult> {
        let mut checked = 1;
        let mut findings: Vec<String> = Vec::new();
        // A connection of its own: one that has written to the full-text index can report a
        // mismatch there that no other connection sees (SQLite 3.54.1).
        let in_use = SqliteConnectOptions::new()
            .filename(self.config().data_dir.join("uguisu.db"))
            .read_only(true)
            .busy_timeout(Duration::from_secs(30))
            .connect()
            .await;
        let problems = match in_use {
            Ok(mut connection) => integrity_problems(&mut connection).await,
            Err(e) => vec![format!("cannot be opened: {e}")],
        };
        findings.extend(
            problems
                .into_iter()
                .map(|problem| format!("uguisu.db: {problem}")),
        );

        if self.config().backups > 0 {
            match newest_copy(&self.config().data_dir.join("backups")).await? {
                None => findings.push("backups/: there is no copy of the database".to_string()),
                Some(path) => {
                    checked += 1;
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    // `immutable` keeps SQLite from putting files of its own next to the copy.
                    let opened = SqliteConnectOptions::new()
                        .filename(&path)
                        .read_only(true)
                        .immutable(true)
                        .connect()
                        .await;
                    let problems = match opened {
                        Ok(mut copy) => {
                            let mut problems = integrity_problems(&mut copy).await;
                            // An empty file is a sound database to SQLite.
                            if problems.is_empty()
                                && sqlx::query("SELECT id FROM podcasts LIMIT 1")
                                    .fetch_optional(&mut copy)
                                    .await
                                    .is_err()
                            {
                                problems.push("not a database of Uguisu".to_string());
                            }
                            problems
                        }
                        Err(e) => vec![format!("cannot be opened: {e}")],
                    };
                    findings.extend(
                        problems
                            .into_iter()
                            .map(|problem| format!("backups/{name}: {problem}")),
                    );
                }
            }
        }
        Ok(CheckResult::of(checked, findings))
    }

    /// Compares the files that describe the archive with the database. They are what the index
    /// is rebuilt from when the database is lost.
    async fn check_records(&self) -> Result<CheckResult> {
        self.ensure_archive_present().await?;
        let podcasts: Vec<i64> = sqlx::query_scalar("SELECT id FROM podcasts ORDER BY dir")
            .fetch_all(self.pool())
            .await?;
        let episodes: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM episodes ORDER BY podcast_id, dir")
                .fetch_all(self.pool())
                .await?;
        let mut checked = 0;
        let mut odd_podcasts = Vec::new();
        for id in podcasts {
            let (files, problems) = self.podcast_record_problems(id).await?;
            checked += files;
            if !problems.is_empty() {
                odd_podcasts.push(id);
            }
        }
        let mut odd_episodes = Vec::new();
        for id in episodes {
            let (files, problems) = self.episode_record_problems(id).await?;
            checked += files;
            if !problems.is_empty() {
                odd_episodes.push(id);
            }
        }
        let mut findings = Vec::new();
        if !odd_podcasts.is_empty() || !odd_episodes.is_empty() {
            // Database and files are written one after the other; what was caught in between
            // agrees at the second look.
            tokio::time::sleep(Duration::from_secs(1)).await;
            for id in odd_podcasts {
                findings.extend(self.podcast_record_problems(id).await?.1);
            }
            for id in odd_episodes {
                findings.extend(self.episode_record_problems(id).await?.1);
            }
        }
        Ok(CheckResult::of(checked, findings))
    }

    /// The number of files looked at, and what is wrong with them.
    async fn podcast_record_problems(&self, id: i64) -> Result<(u64, Vec<String>)> {
        let mut records = Records::new(self.archive_dir());
        let Some(podcast) = self.podcast(id).await? else {
            return Ok((0, Vec::new()));
        };
        records
            .json(&format!("{}/podcast.json", podcast.dir), |json| {
                json["title"].is_string()
            })
            .await?;
        records
            .json(&format!("{}/uguisu.json", podcast.dir), |json| {
                json["feed_token"].as_str() == Some(podcast.feed_token.as_str())
            })
            .await?;
        if let Some(cover) = &podcast.cover_file {
            records.present(&format!("{}/{cover}", podcast.dir)).await?;
        }
        let snapshots: Vec<(String, String)> =
            sqlx::query_as("SELECT path, blake3 FROM feed_snapshots WHERE podcast_id = ?")
                .bind(id)
                .fetch_all(self.pool())
                .await?;
        for (path, hash) in snapshots {
            records
                .content(&path, |bytes| blake3::hash(bytes).to_hex().as_str() == hash)
                .await?;
        }
        Ok((records.checked, records.problems))
    }

    async fn episode_record_problems(&self, id: i64) -> Result<(u64, Vec<String>)> {
        let mut records = Records::new(self.archive_dir());
        let episode: Option<(String, String, String, String)> = sqlx::query_as(
            "SELECT p.dir, e.dir, e.guid, e.meta_hash FROM episodes e \
             JOIN podcasts p ON p.id = e.podcast_id WHERE e.id = ?",
        )
        .bind(id)
        .fetch_optional(self.pool())
        .await?;
        let Some((podcast_dir, dir, guid, meta_hash)) = episode else {
            return Ok((0, Vec::new()));
        };
        let metadata = archive::metadata_dir(&podcast_dir, &dir);
        let media: Vec<(String, String)> =
            sqlx::query_as("SELECT path, blake3 FROM media_files WHERE episode_id = ?")
                .bind(id)
                .fetch_all(self.pool())
                .await?;
        let attachments: Vec<(String, String)> = sqlx::query_as(
            "SELECT path, blake3 FROM attachments \
             WHERE episode_id = ? AND path IS NOT NULL AND blake3 IS NOT NULL",
        )
        .bind(id)
        .fetch_all(self.pool())
        .await?;
        let revisions: Vec<(i64, String)> =
            sqlx::query_as("SELECT seen_at, meta_hash FROM episode_revisions WHERE episode_id = ?")
                .bind(id)
                .fetch_all(self.pool())
                .await?;

        let prefix = format!("{podcast_dir}/");
        let expected: BTreeSet<(&str, &str)> = media
            .iter()
            .chain(&attachments)
            .map(|(path, hash)| {
                let path = path.strip_prefix(&prefix).unwrap_or(path);
                (path, hash.as_str())
            })
            .collect();
        records
            .json(&format!("{metadata}/episode.json"), |json| {
                let listed: BTreeSet<(&str, &str)> = json["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|file| Some((file["path"].as_str()?, file["blake3"].as_str()?)))
                    .collect();
                json["id"].as_i64() == Some(id)
                    && json["guid"].as_str() == Some(guid.as_str())
                    && json["hash"].as_str() == Some(meta_hash.as_str())
                    && listed == expected
            })
            .await?;
        for (seen_at, hash) in revisions {
            let name = revision_file_name(seen_at, &hash, &meta_hash);
            records.present(&format!("{metadata}/{name}")).await?;
        }
        for (path, hash) in &media {
            let (checksum, named) = archive::checksum_location(path);
            records
                .content(&checksum, |bytes| {
                    std::str::from_utf8(bytes)
                        .ok()
                        .and_then(|line| line.trim_end().split_once("  "))
                        == Some((hash.as_str(), named.as_str()))
                })
                .await?;
        }
        Ok((records.checked, records.problems))
    }

    /// Lists what lies in the archive without belonging to it: leftovers, files put there by
    /// hand, directories of podcasts that were removed while their files were kept. Nothing is
    /// deleted. What changed more recently than `settled` ago is passed over.
    pub async fn unknown_files(&self, settled: Duration) -> Result<CheckResult> {
        self.ensure_archive_present().await?;
        let root = self.archive_dir();
        // The disk first, the database second: what is added in between is known by then.
        // Directories are needed to decide what to descend into, so the walk lists everything.
        let entries = tokio::task::spawn_blocking(move || walk(&root)).await??;

        let mut files: HashSet<String> = ["archive.json", "uguisu.json"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let mut dirs: HashSet<String> = HashSet::new();
        let podcasts: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT dir, cover_file FROM podcasts")
                .fetch_all(self.pool())
                .await?;
        for (dir, cover) in podcasts {
            files.insert(format!("{dir}/podcast.json"));
            files.insert(format!("{dir}/uguisu.json"));
            files.extend(cover.map(|cover| format!("{dir}/{cover}")));
            for inner in ["feeds", "episodes", "metadata"] {
                dirs.insert(format!("{dir}/{inner}"));
            }
            dirs.insert(dir);
        }
        let episodes: Vec<(String, String)> = sqlx::query_as(
            "SELECT p.dir, e.dir FROM episodes e JOIN podcasts p ON p.id = e.podcast_id",
        )
        .fetch_all(self.pool())
        .await?;
        for (podcast_dir, dir) in episodes {
            let metadata = archive::metadata_dir(&podcast_dir, &dir);
            files.insert(format!("{metadata}/item.xml"));
            files.insert(format!("{metadata}/episode.json"));
            dirs.insert(format!("{metadata}/versions"));
            dirs.insert(metadata);
        }
        // Imported episodes have no entry in a feed and thus none of these.
        let revisions: Vec<(String, String, String, i64, String)> = sqlx::query_as(
            "SELECT p.dir, e.dir, e.meta_hash, r.seen_at, r.meta_hash FROM episodes e \
             JOIN podcasts p ON p.id = e.podcast_id \
             JOIN episode_revisions r ON r.episode_id = e.id",
        )
        .fetch_all(self.pool())
        .await?;
        for (podcast_dir, dir, current, seen_at, hash) in revisions {
            files.insert(format!(
                "{}/{}",
                archive::metadata_dir(&podcast_dir, &dir),
                revision_file_name(seen_at, &hash, &current)
            ));
        }
        let media: Vec<String> = sqlx::query_scalar("SELECT path FROM media_files")
            .fetch_all(self.pool())
            .await?;
        for path in media {
            files.insert(archive::checksum_location(&path).0);
            files.insert(path);
        }
        let others: Vec<String> = sqlx::query_scalar(
            "SELECT path FROM feed_snapshots \
             UNION ALL SELECT path FROM attachments WHERE path IS NOT NULL",
        )
        .fetch_all(self.pool())
        .await?;
        files.extend(others);

        let mut checked = 0;
        let mut findings = Vec::new();
        // An unknown directory is one finding, whatever is in it.
        let mut skipped: Option<String> = None;
        for entry in entries {
            if let Some(dir) = &skipped
                && entry.path.starts_with(dir.as_str())
            {
                continue;
            }
            let name = entry.path.rsplit('/').next().unwrap_or_default();
            if belongs_to_system(name) {
                skipped = entry.is_dir.then(|| format!("{}/", entry.path));
                continue;
            }
            if entry.is_dir {
                if !dirs.contains(&entry.path) {
                    let path = format!("{}/", entry.path);
                    if entry.age >= settled {
                        findings.push(path.clone());
                    }
                    skipped = Some(path);
                }
                continue;
            }
            checked += 1;
            let in_progress = name.ends_with(".part") || name == "download.part.json";
            let known = files.contains(&entry.path)
                // A damaged copy that could not be repaired, see docs/ARCHIVE.md.
                || (name.starts_with("damaged-") && entry.path.contains("/metadata/"))
                || (in_progress && entry.age < ABANDONED_AFTER);
            if !known && entry.age >= settled {
                findings.push(entry.path);
            }
        }
        Ok(CheckResult::of(checked, findings))
    }
}

/// Marks a check as being done for as long as it lives.
struct Active<'a>(&'a Checks, CheckKind);

impl<'a> Active<'a> {
    fn new(checks: &'a Checks, kind: CheckKind) -> Self {
        checks.active.lock().unwrap().insert(kind);
        Self(checks, kind)
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.active.lock().unwrap().remove(&self.1);
    }
}

/// What `PRAGMA integrity_check` finds. A database too broken for the check is a finding, too.
async fn integrity_problems(connection: &mut sqlx::SqliteConnection) -> Vec<String> {
    match sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
        .fetch_all(connection)
        .await
    {
        Ok(lines) => lines.into_iter().filter(|line| line != "ok").collect(),
        Err(e) => vec![format!("cannot be read: {e}")],
    }
}

async fn newest_copy(dir: &Path) -> Result<Option<PathBuf>> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
    };
    let mut newest: Option<String> = None;
    while let Some(entry) = entries.next_entry().await? {
        if let Ok(name) = entry.file_name().into_string()
            && name.starts_with("uguisu-")
            && name.ends_with(".db")
        {
            // The names sort by time.
            newest = newest.max(Some(name));
        }
    }
    Ok(newest.map(|name| dir.join(name)))
}

/// Looks at the files that describe the archive and collects what is wrong with them.
struct Records {
    root: PathBuf,
    checked: u64,
    problems: Vec<String>,
}

impl Records {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            checked: 0,
            problems: Vec::new(),
        }
    }

    async fn present(&mut self, path: &str) -> Result<()> {
        self.checked += 1;
        if !tokio::fs::try_exists(self.root.join(path)).await? {
            self.problems.push(format!("{path}: missing"));
        }
        Ok(())
    }

    async fn read(&mut self, path: &str) -> Result<Option<Vec<u8>>> {
        self.checked += 1;
        match tokio::fs::read(self.root.join(path)).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.problems.push(format!("{path}: missing"));
                Ok(None)
            }
            Err(e) => Err(e).with_context(|| format!("cannot read {path}")),
        }
    }

    async fn content(&mut self, path: &str, fits: impl Fn(&[u8]) -> bool) -> Result<()> {
        if let Some(bytes) = self.read(path).await?
            && !fits(&bytes)
        {
            self.problems
                .push(format!("{path}: does not match the database"));
        }
        Ok(())
    }

    async fn json(&mut self, path: &str, fits: impl Fn(&serde_json::Value) -> bool) -> Result<()> {
        if let Some(bytes) = self.read(path).await? {
            match serde_json::from_slice(&bytes) {
                Err(_) => self.problems.push(format!("{path}: not readable as JSON")),
                Ok(json) if !fits(&json) => self
                    .problems
                    .push(format!("{path}: does not match the database")),
                Ok(_) => {}
            }
        }
        Ok(())
    }
}

struct Entry {
    /// Relative to the archive, with `/` between the parts.
    path: String,
    is_dir: bool,
    age: Duration,
}

/// Everything below `root`, each directory right before what is in it. Links are not followed.
fn walk(root: &Path) -> Result<Vec<Entry>> {
    fn visit(dir: &Path, prefix: &str, found: &mut Vec<Entry>) -> Result<()> {
        let listed = match std::fs::read_dir(dir) {
            Ok(listed) => listed,
            // Removed while the walk was under way.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !prefix.is_empty() => {
                return Ok(());
            }
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
        };
        let mut entries = listed.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let path = format!("{prefix}{}", entry.file_name().to_string_lossy());
            let is_dir = metadata.is_dir();
            found.push(Entry {
                path: path.clone(),
                is_dir,
                age: metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.elapsed().ok())
                    .unwrap_or_default(),
            });
            if is_dir {
                visit(&entry.path(), &format!("{path}/"), found)?;
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    visit(root, "", &mut found)?;
    Ok(found)
}

/// Files that operating systems and storage devices put everywhere.
fn belongs_to_system(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "@eaDir" | "#recycle" | "lost+found" | "Thumbs.db" | "desktop.ini"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_are_due_after_their_interval() {
        let done = |finished_at, error: Option<&str>| CheckResult {
            finished_at,
            error: error.map(str::to_string),
            ..CheckResult::default()
        };
        // Off, and never done.
        assert_eq!(next_at(Some(&done(1000, None)), 0), None);
        assert_eq!(next_at(None, 0), None);
        assert_eq!(next_at(None, 7), Some(0));
        assert_eq!(next_at(Some(&done(1000, None)), 7), Some(1000 + 7 * DAY));
        // A check that was not possible does not wait for its interval.
        assert_eq!(
            next_at(Some(&done(1000, Some("no share"))), 30),
            Some(1000 + RETRY_AFTER)
        );
    }

    #[test]
    fn names_of_checks_are_stable() {
        for kind in CheckKind::ALL {
            assert_eq!(CheckKind::from_key(kind.key()), Some(kind));
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.key());
        }
        assert_eq!(CheckKind::from_key("nonsense"), None);
    }
}
