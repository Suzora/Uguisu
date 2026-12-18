//! End-to-end test of the archive engine against a local feed server:
//! add → download → re-publish → source feed changes → fixity check.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::routing::get;
use uguisu_core::checks::CheckKind;
use uguisu_core::{Config, Uguisu, rss};

/// `metadata/<episode>/` of the media file `episodes/<episode>.<ext>`.
fn metadata_of(media: &std::path::Path) -> std::path::PathBuf {
    let podcast = media.parent().unwrap().parent().unwrap();
    podcast.join("metadata").join(media.file_stem().unwrap())
}

/// An archive written by Uguisu must not raise a finding by itself: its descriptive files agree
/// with the database, and it holds nothing unknown.
async fn assert_consistent(uguisu: &Uguisu) {
    let records = uguisu.check(CheckKind::Records).await;
    assert_eq!((&records.error, &records.findings), (&None, &vec![]));
    assert!(records.checked > 0);
    let unknown = uguisu.unknown_files(Duration::ZERO).await.unwrap();
    assert_eq!(unknown.findings, Vec::<String>::new());
}

fn feed(items: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
<channel>
  <title>Test Cast</title>
  <link>https://example.org</link>
  <description>A feed for tests</description>
  <itunes:image href="BASE/cover.png"/>
  {items}
</channel>
</rss>"#
    )
}

fn item(n: u32, title: &str) -> String {
    format!(
        r#"<item><title>{title}</title><guid>ep-{n}</guid>
<pubDate>Mon, 0{n} Jan 2024 10:00:00 +0000</pubDate>
<enclosure url="BASE/audio/{n}.mp3?session=1" type="audio/mpeg" length="10"/></item>"#
    )
}

/// Checks a published feed against what podcast apps rely on: RSS 2.0 with the required
/// channel elements, and for every item a unique identifier, a usable enclosure pointing at
/// the archive and, if present, a date in the standard format.
fn assert_valid_feed(xml: &str) {
    let doc = roxmltree::Document::parse(xml).expect("the feed is well-formed XML");
    let rss = doc.root_element();
    assert_eq!(rss.tag_name().name(), "rss");
    assert_eq!(rss.attribute("version"), Some("2.0"));
    let own = |node: roxmltree::Node, name: &str| -> Vec<String> {
        node.children()
            .filter(|c| c.tag_name().name() == name && c.tag_name().namespace().is_none())
            .map(|c| c.text().unwrap_or_default().trim().to_string())
            .collect()
    };
    let channels: Vec<_> = rss.children().filter(|c| c.is_element()).collect();
    assert_eq!(channels.len(), 1, "exactly one channel");
    let channel = channels[0];
    assert_eq!(channel.tag_name().name(), "channel");
    for required in ["title", "link", "description"] {
        assert_eq!(
            own(channel, required).len(),
            1,
            "one <{required}> in the channel"
        );
    }
    assert!(!own(channel, "title")[0].is_empty());
    assert!(own(channel, "link")[0].starts_with("http"));

    let mut guids = std::collections::HashSet::new();
    for item in channel.children().filter(|c| c.tag_name().name() == "item") {
        let guid = own(item, "guid");
        assert_eq!(guid.len(), 1, "one <guid> per item");
        assert!(!guid[0].is_empty());
        assert!(guids.insert(guid[0].clone()), "duplicate guid {}", guid[0]);
        assert!(
            !own(item, "title").is_empty() || !own(item, "description").is_empty(),
            "an item needs a title or a description"
        );
        let enclosures: Vec<_> = item
            .children()
            .filter(|c| c.tag_name().name() == "enclosure" && c.tag_name().namespace().is_none())
            .collect();
        assert_eq!(enclosures.len(), 1, "one <enclosure> per item");
        let enclosure = enclosures[0];
        let url = enclosure.attribute("url").expect("enclosure url");
        assert!(url.starts_with("https://archive.example/media/"), "{url}");
        assert!(!url.contains(' '));
        let length: u64 = enclosure
            .attribute("length")
            .expect("enclosure length")
            .parse()
            .expect("numeric length");
        assert!(length > 0);
        assert!(
            enclosure
                .attribute("type")
                .expect("enclosure type")
                .contains('/')
        );
        for date in own(item, "pubDate") {
            assert!(
                uguisu_core::feed::parse_date(&date).is_some(),
                "unreadable date {date}"
            );
            assert!(date.ends_with("+0000") || date.ends_with("GMT"), "{date}");
        }
    }
}

type FeedBody = Arc<Mutex<String>>;

async fn start_source(body: FeedBody) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let base_for_feed = base.clone();
    let app = Router::new()
        .route(
            "/feed.xml",
            get(move |State(body): State<FeedBody>| {
                let base = base_for_feed.clone();
                async move {
                    let xml = body.lock().unwrap().replace("BASE", &base);
                    ([(CONTENT_TYPE, "application/rss+xml")], xml)
                }
            }),
        )
        .route(
            "/blog.xml",
            get(|| async {
                (
                    [(CONTENT_TYPE, "application/rss+xml")],
                    "<rss version=\"2.0\"><channel><title>Blog</title>\
                     <item><title>A post</title><guid>post-1</guid></item></channel></rss>",
                )
            }),
        )
        .route(
            "/show",
            get(|| async {
                (
                    [(CONTENT_TYPE, "text/html")],
                    "<!doctype html><html><head><title>Show</title>\
                     <link rel=\"alternate\" type=\"application/rss+xml\" href=\"/blog.xml\">\
                     <link rel=\"alternate\" type=\"application/rss+xml\" href=\"/missing.xml\">\
                     <link rel=\"alternate\" type=\"application/rss+xml\" href=\"feed.xml\">\
                     </head><body><p>Welcome<br></body></html>",
                )
            }),
        )
        .route(
            "/audio/{file}",
            get(
                |axum::extract::Path(file): axum::extract::Path<String>| async move {
                    // `mirror-x.mp3` serves the same bytes as `x.mp3`: a moved but unchanged file.
                    let name = file.trim_start_matches("mirror-");
                    ([(CONTENT_TYPE, "audio/mpeg")], format!("fake audio {name}"))
                },
            ),
        )
        .route(
            "/files/{file}",
            get(
                |axum::extract::Path(file): axum::extract::Path<String>| async move {
                    if file.starts_with("missing") {
                        Err(axum::http::StatusCode::NOT_FOUND)
                    } else if file.starts_with("talk") {
                        Ok((
                            [(CONTENT_TYPE, "text/vtt")],
                            "WEBVTT\n\n1\n00:00:01.000 --> 00:00:04.000\n\
                             <v Ada>Welcome to the marshland walk.</v>\n\n\
                             2\n00:00:04.500 --> 00:00:09.000\nWe heard a bittern booming.\n"
                                .to_string(),
                        ))
                    } else {
                        Ok(([(CONTENT_TYPE, "text/plain")], format!("content of {file}")))
                    }
                },
            ),
        )
        .route(
            "/cover.png",
            get(|| async { ([(CONTENT_TYPE, "image/png")], "fake png") }),
        )
        .with_state(body);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// A podcast can be looked at before it is archived; looking changes nothing.
#[tokio::test]
async fn a_podcast_is_previewed_without_archiving_it() {
    let source_feed: FeedBody = Arc::new(Mutex::new(feed(&format!(
        "{}{}",
        item(1, "First"),
        item(2, "Second")
    ))));
    let base = start_source(source_feed).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();

    let preview = uguisu.preview(&format!("{base}/feed.xml")).await.unwrap();
    assert_eq!(preview.feed_url, format!("{base}/feed.xml"));
    assert_eq!(preview.archived, None);
    let titles: Vec<&str> = preview.episodes.iter().map(|e| e.title.as_str()).collect();
    assert_eq!(titles, ["Second", "First"], "newest first");
    assert!(preview.episodes.iter().all(|e| e.has_media));

    // Nothing was written: no podcast, no files.
    assert!(uguisu.podcasts().await.unwrap().is_empty());
    let entries: Vec<String> = std::fs::read_dir(data.path().join("archive"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(entries, ["archive.json"]);

    // Once archived, the preview points to it.
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    let preview = uguisu.preview(&format!("{base}/feed.xml")).await.unwrap();
    assert_eq!(preview.archived, Some(id));
}

#[tokio::test]
async fn archive_flow() {
    let source_feed: FeedBody = Arc::new(Mutex::new(feed(&format!(
        "{}{}",
        item(2, "Second"),
        item(1, "First")
    ))));
    let base = start_source(source_feed.clone()).await;

    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();

    // Add: both episodes are indexed, the raw feed is snapshotted, the cover is stored.
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    assert_eq!(
        uguisu
            .add_podcast(&format!("{base}/feed.xml"))
            .await
            .unwrap(),
        id,
        "adding the same feed twice must not create a duplicate"
    );
    let podcast = uguisu.podcast(id).await.unwrap().unwrap();
    assert_eq!(podcast.title, "Test Cast");
    assert_eq!(podcast.cover_file.as_deref(), Some("cover.png"));
    let podcast_dir = uguisu.archive_path(&podcast.dir);
    assert!(podcast_dir.join("podcast.json").exists());
    assert_eq!(
        std::fs::read_dir(podcast_dir.join("feeds"))
            .unwrap()
            .count(),
        1
    );

    // Download: files land on disk next to their sidecars, hashes are recorded.
    assert_eq!(uguisu.download_pending().await.unwrap(), 2);
    let episodes = uguisu.episodes(id).await.unwrap();
    assert_eq!(episodes.len(), 2);
    assert_eq!(episodes[0].episode.title, "Second");
    for view in &episodes {
        let path = uguisu.archive_path(view.media_path.as_deref().expect("episode is archived"));
        assert!(path.exists());
        assert_eq!(path.parent().unwrap().file_name().unwrap(), "episodes");
        let metadata = metadata_of(&path);
        assert!(metadata.join("media.mp3.blake3").exists());
        assert!(metadata.join("episode.json").exists());
        assert!(metadata.join("item.xml").exists());
        assert_eq!(view.media_mime.as_deref(), Some("audio/mpeg"));
    }
    assert_eq!(
        std::fs::read_to_string(uguisu.archive_path(episodes[1].media_path.as_deref().unwrap()))
            .unwrap(),
        "fake audio 1.mp3"
    );

    // Re-publish: original GUIDs, enclosures pointing at the archive.
    let published = uguisu.feed_episodes(id).await.unwrap();
    let xml = rss::build_feed(&podcast, &published, &[], "https://archive.example");
    assert_valid_feed(&xml);
    let republished = uguisu_core::feed::parse(xml.as_bytes()).unwrap();
    assert_eq!(republished.items.len(), 2);
    assert_eq!(republished.items[0].guid, "ep-2");
    let enclosure = republished.items[0].enclosure_url.as_deref().unwrap();
    assert!(
        enclosure.starts_with(&format!(
            "https://archive.example/media/{}/",
            podcast.feed_token
        )) && enclosure.ends_with("/media.mp3"),
        "unexpected enclosure {enclosure}"
    );

    // The source drops episode 1, renames episode 2 and publishes episode 3.
    *source_feed.lock().unwrap() = feed(&format!(
        "{}{}",
        item(3, "Third"),
        item(2, "Second (remastered)")
    ));
    uguisu.refresh(id).await.unwrap();
    assert_eq!(
        std::fs::read_dir(podcast_dir.join("feeds"))
            .unwrap()
            .count(),
        2
    );
    let episodes = uguisu.episodes(id).await.unwrap();
    assert_eq!(episodes.len(), 3, "a removed episode stays in the archive");
    let first = episodes.iter().find(|e| e.episode.guid == "ep-1").unwrap();
    assert!(first.episode.removed_at.is_some());
    assert!(first.media_path.is_some());
    let second = episodes.iter().find(|e| e.episode.guid == "ep-2").unwrap();
    assert_eq!(second.episode.title, "Second (remastered)");
    assert!(second.episode.removed_at.is_none());
    let revisions: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM episode_revisions WHERE episode_id = ?")
            .bind(second.episode.id)
            .fetch_one(uguisu.pool())
            .await
            .unwrap();
    assert_eq!(revisions, 2, "the old title is kept as a revision");

    // Removed episodes are published or hidden depending on the podcast setting.
    let podcast = uguisu.podcast(id).await.unwrap().unwrap();
    let published = uguisu.feed_episodes(id).await.unwrap();
    let with_removed = rss::build_feed(&podcast, &published, &[], "https://archive.example");
    assert!(with_removed.contains("<guid>ep-1</guid>"));
    uguisu.set_options(id, false, false).await.unwrap();
    let podcast = uguisu.podcast(id).await.unwrap().unwrap();
    let without_removed = rss::build_feed(&podcast, &published, &[], "https://archive.example");
    assert!(!without_removed.contains("ep-1</guid>"));

    // Fixity: intact files pass, a damaged file is detected and queued again.
    uguisu.download_pending().await.unwrap();
    let report = uguisu.verify().await.unwrap();
    assert_eq!((report.checked, report.ok), (3, 3));
    let damaged = uguisu.archive_path(first.media_path.as_deref().unwrap());
    std::fs::write(&damaged, "bit rot").unwrap();
    let report = uguisu.verify().await.unwrap();
    assert_eq!(report.ok, 2);
    assert_eq!(report.corrupt.len(), 1);
    assert_eq!(uguisu.stats().await.unwrap().archived, 2);
    assert_eq!(uguisu.download_pending().await.unwrap(), 1);
    assert_eq!(
        std::fs::read_to_string(&damaged).unwrap(),
        "fake audio 1.mp3"
    );
    assert_eq!(uguisu.verify().await.unwrap().ok, 3);
    assert_consistent(&uguisu).await;

    // Removing keeps the files by default; deleting them is an explicit choice.
    uguisu.remove_podcast(id, false).await.unwrap();
    assert!(uguisu.podcast(id).await.unwrap().is_none());
    assert_eq!(uguisu.stats().await.unwrap().episodes, 0);
    assert!(podcast_dir.join("podcast.json").exists());
    assert!(damaged.exists());
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    uguisu.remove_podcast(id, true).await.unwrap();
    assert!(!podcast_dir.exists());
}

#[tokio::test]
async fn private_addresses_are_refused_by_default() {
    let data = tempfile::tempdir().unwrap();
    let uguisu = Uguisu::open(Config::new(data.path())).await.unwrap();
    let error = uguisu
        .add_podcast("http://127.0.0.1:9/feed.xml")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("private or local"), "{error:#}");
}

fn item_with_file(n: u32, file: &str) -> String {
    format!(
        r#"<item><title>Episode {n}</title><guid>ep-{n}</guid>
<pubDate>Mon, 0{n} Jan 2024 10:00:00 +0000</pubDate>
<enclosure url="BASE/audio/{file}" type="audio/mpeg" length="10"/></item>"#
    )
}

/// When the feed offers a better file than its enclosure, that one is archived; episodes that
/// are already archived are not fetched again because of it.
#[tokio::test]
async fn the_best_offered_file_is_archived() {
    let alternatives = |n: u32| {
        format!(
            r#"<podcast:alternateEnclosure xmlns:podcast="https://podcastindex.org/namespace/1.0"
                 type="audio/mpeg" bitrate="64000" default="true">
                 <podcast:source uri="BASE/audio/{n}.mp3"/></podcast:alternateEnclosure>
               <podcast:alternateEnclosure xmlns:podcast="https://podcastindex.org/namespace/1.0"
                 type="audio/mpeg" bitrate="320000">
                 <podcast:source uri="BASE/audio/{n}-hq.mp3"/></podcast:alternateEnclosure></item>"#
        )
    };
    let with_alternatives =
        |n: u32| item_with_file(n, &format!("{n}.mp3")).replace("</item>", &alternatives(n));
    let source_feed: FeedBody = Arc::new(Mutex::new(feed(&format!(
        "{}{}",
        with_alternatives(2),
        item_with_file(1, "1.mp3")
    ))));
    let base = start_source(source_feed.clone()).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 2);

    let episodes = uguisu.episodes(id).await.unwrap();
    let two = episodes.iter().find(|e| e.episode.guid == "ep-2").unwrap();
    let path = uguisu.archive_path(two.media_path.as_deref().unwrap());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "fake audio 2-hq.mp3"
    );
    // The record keeps what the feed states, and where the file came from.
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(metadata_of(&path).join("episode.json")).unwrap())
            .unwrap();
    assert_eq!(json["enclosure"]["url"], format!("{base}/audio/2.mp3"));
    assert_eq!(json["files"][0]["source"], format!("{base}/audio/2-hq.mp3"));
    let one = episodes.iter().find(|e| e.episode.guid == "ep-1").unwrap();
    assert_eq!(
        std::fs::read_to_string(uguisu.archive_path(one.media_path.as_deref().unwrap())).unwrap(),
        "fake audio 1.mp3"
    );

    // Episode 1 is archived already. A better file offered later is not a reason to fetch it
    // again, also not with replaced files kept.
    uguisu.set_options(id, true, true).await.unwrap();
    *source_feed.lock().unwrap() =
        feed(&format!("{}{}", with_alternatives(2), with_alternatives(1)));
    uguisu.refresh(id).await.unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 0);
    assert_eq!(uguisu.verify().await.unwrap().ok, 2);

    // A damaged copy of it is repaired from the file it was, not replaced by the better one.
    let one_path = uguisu.archive_path(one.media_path.as_deref().unwrap());
    std::fs::write(&one_path, "bit rot").unwrap();
    assert_eq!(uguisu.verify().await.unwrap().corrupt.len(), 1);
    uguisu.download_pending().await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&one_path).unwrap(),
        "fake audio 1.mp3"
    );
    let verified = uguisu.verify().await.unwrap();
    assert_eq!((verified.ok, verified.checked), (2, 2));
    assert_consistent(&uguisu).await;
}

#[tokio::test]
async fn replaced_media_is_kept_as_a_new_version() {
    let source_feed: FeedBody = Arc::new(Mutex::new(feed(&format!(
        "{}{}",
        item_with_file(2, "2.mp3"),
        item_with_file(1, "1.mp3")
    ))));
    let base = start_source(source_feed.clone()).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 2);

    // The source re-uploads episode 2 under a new name and merely moves episode 1.
    let replaced = feed(&format!(
        "{}{}",
        item_with_file(2, "2-remastered.mp3"),
        item_with_file(1, "mirror-1.mp3")
    ));

    // By default a new address does not trigger a second download.
    *source_feed.lock().unwrap() = replaced.clone();
    uguisu.refresh(id).await.unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 0);

    // With versions enabled, the next change of address does.
    uguisu.set_options(id, true, true).await.unwrap();
    *source_feed.lock().unwrap() = feed(&format!(
        "{}{}",
        item_with_file(2, "2-final.mp3"),
        item_with_file(1, "mirror-mirror-1.mp3")
    ));
    uguisu.refresh(id).await.unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 2);
    assert_eq!(
        uguisu.download_pending().await.unwrap(),
        0,
        "nothing is left queued"
    );

    let episodes = uguisu.episodes(id).await.unwrap();
    let two = episodes.iter().find(|e| e.episode.guid == "ep-2").unwrap();
    assert_eq!(two.media_versions, 2);
    assert_eq!(
        two.media_file_name().as_deref(),
        Some("media.v2.mp3"),
        "the newest copy is published under a new address"
    );
    // The newest copy is the one in `episodes/`; the first one is kept as a version.
    let path = two.media_path.as_deref().unwrap();
    let (podcast_dir, file) = path.split_once("/episodes/").unwrap();
    assert!(!file.contains('/'));
    let newest = uguisu.archive_path(path);
    assert_eq!(
        std::fs::read_to_string(&newest).unwrap(),
        "fake audio 2-final.mp3"
    );
    let metadata = uguisu
        .archive_path(podcast_dir)
        .join("metadata")
        .join(file.trim_end_matches(".mp3"));
    assert_eq!(
        std::fs::read_to_string(metadata.join("versions/v1.mp3")).unwrap(),
        "fake audio 2.mp3",
        "the first copy is still there"
    );
    assert!(metadata.join("versions/v1.mp3.blake3").exists());
    assert!(metadata.join("media.mp3.blake3").exists());

    // An unchanged file under a new address is not stored twice.
    let one = episodes.iter().find(|e| e.episode.guid == "ep-1").unwrap();
    assert_eq!(one.media_versions, 1);
    assert_eq!(one.media_file_name().as_deref(), Some("media.mp3"));
    let one_path = one.media_path.as_deref().unwrap();
    let (_, one_file) = one_path.split_once("/episodes/").unwrap();
    assert!(
        !uguisu
            .archive_path(podcast_dir)
            .join("metadata")
            .join(one_file.trim_end_matches(".mp3"))
            .join("download.part")
            .exists()
    );

    assert_eq!(uguisu.verify().await.unwrap().ok, 3);
    assert_consistent(&uguisu).await;
}

#[tokio::test]
async fn files_are_rechecked_when_their_last_check_is_old() {
    let source_feed: FeedBody = Arc::new(Mutex::new(feed(&format!(
        "{}{}",
        item_with_file(2, "2.mp3"),
        item_with_file(1, "1.mp3")
    ))));
    let base = start_source(source_feed).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    uguisu.download_pending().await.unwrap();
    let day = std::time::Duration::from_secs(24 * 3600);

    // Freshly downloaded files are not due.
    assert_eq!(uguisu.verify_due(30 * day, 10).await.unwrap().checked, 0);
    assert_eq!(uguisu.stats().await.unwrap().damaged, 0);

    // One file was last checked long ago and has been damaged since.
    let episodes = uguisu.episodes(id).await.unwrap();
    let old = episodes[0].media_path.clone().unwrap();
    sqlx::query("UPDATE media_files SET verified_at = verified_at - 40 * 86400 WHERE path = ?")
        .bind(&old)
        .execute(uguisu.pool())
        .await
        .unwrap();
    std::fs::write(uguisu.archive_path(&old), "bit rot").unwrap();

    let report = uguisu.verify_due(30 * day, 10).await.unwrap();
    assert_eq!((report.checked, report.ok), (1, 0));
    assert_eq!(report.corrupt, vec![old]);
    let stats = uguisu.stats().await.unwrap();
    assert_eq!((stats.damaged, stats.archived), (1, 1));
    let episodes = uguisu.episodes(id).await.unwrap();
    assert_eq!(episodes[0].media_damaged, 1);
    assert!(episodes[0].media_path.is_none());
}

#[tokio::test]
async fn published_feed_keeps_the_original_items() {
    let source = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd"
     xmlns:podcast="https://podcastindex.org/namespace/1.0" xmlns:custom="https://example.org/ns">
<channel>
  <title>Rich Cast</title>
  <description>A feed with extensions</description>
  <itunes:image href="BASE/cover.png"/>
  <item>
    <title>Chapters &amp; people</title>
    <guid isPermaLink="false">rich-1</guid>
    <pubDate>Mon, 01 Jan 2024 10:00:00 +0000</pubDate>
    <enclosure url="BASE/audio/1.mp3?session=abc" type="audio/mpeg" length="10"/>
    <podcast:chapters url="BASE/files/chapters.json" type="application/json+chapters"/>
    <podcast:transcript url="BASE/files/transcript.vtt?session=abc" type="text/vtt"/>
    <podcast:transcript url="BASE/files/missing.srt" type="application/srt"/>
    <itunes:image href="BASE/files/episode.png"/>
    <podcast:person role="host">Mika Tanabe</podcast:person>
    <custom:mood>calm</custom:mood>
    <description><![CDATA[<p>Show notes with <a href="https://example.org">a link</a></p>]]></description>
  </item>
  <item>
    <title>Older, with the cover repeated as its image</title>
    <guid>rich-0</guid>
    <pubDate>Fri, 01 Dec 2023 10:00:00 +0000</pubDate>
    <enclosure url="BASE/audio/0.mp3" type="audio/mpeg" length="10"/>
    <itunes:image href="BASE/cover.png?size=small"/>
  </item>
</channel>
</rss>"#;
    let base = start_source(Arc::new(Mutex::new(source.to_string()))).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 2);

    // The files the episode links to are archived next to its media. The second episode's
    // image only repeats the podcast cover and is not stored again.
    let attachments = uguisu.attachments(id).await.unwrap();
    let mut names: Vec<&str> = attachments.iter().map(|a| a.file_name()).collect();
    names.sort();
    assert_eq!(names.len(), 3, "{names:?}");
    assert!(names[0].starts_with("chapters-") && names[0].ends_with(".json"));
    assert!(names[1].starts_with("image-") && names[1].ends_with(".png"));
    assert!(names[2].starts_with("transcript-") && names[2].ends_with(".vtt"));
    let transcript = attachments
        .iter()
        .find(|a| a.file_name() == names[2])
        .unwrap();
    assert_eq!(transcript.mime, "text/vtt");
    assert_eq!(
        std::fs::read_to_string(uguisu.archive_path(&transcript.path)).unwrap(),
        "content of transcript.vtt"
    );
    let episodes = uguisu.episodes(id).await.unwrap();
    assert_eq!(episodes[0].attachment_count, 3);
    assert_eq!(episodes[1].attachment_count, 0);
    assert_eq!(uguisu.episodes_page(id, 1).await.unwrap().len(), 2);
    assert!(uguisu.episodes_page(id, 2).await.unwrap().is_empty());
    // Linked files are kept with the episode's other metadata.
    assert_eq!(
        uguisu.archive_path(&transcript.path).parent().unwrap(),
        metadata_of(&uguisu.archive_path(episodes[0].media_path.as_deref().unwrap()))
    );

    let podcast = uguisu.podcast(id).await.unwrap().unwrap();
    let published = uguisu.feed_episodes(id).await.unwrap();
    let xml = rss::build_feed(
        &podcast,
        &published,
        &attachments,
        "https://archive.example",
    );
    assert_valid_feed(&xml);

    // What the publisher put into the item is still there, byte for byte.
    for original in [
        r#"<podcast:person role="host">Mika Tanabe</podcast:person>"#,
        "<custom:mood>calm</custom:mood>",
        r#"<![CDATA[<p>Show notes with <a href="https://example.org">a link</a></p>]]>"#,
        r#"<guid isPermaLink="false">rich-1</guid>"#,
    ] {
        assert!(xml.contains(original), "missing {original} in\n{xml}");
    }
    // Links to archived files point at the archive; the one that could not be fetched stays.
    let archive = format!("https://archive.example/media/{}/", podcast.feed_token);
    for (tag, name) in [
        ("<podcast:chapters url=\"", names[0]),
        ("<itunes:image href=\"", names[1]),
        ("<podcast:transcript url=\"", names[2]),
    ] {
        let prefix = format!("{tag}{archive}");
        let found = xml.match_indices(&prefix).any(|(start, _)| {
            let value = &xml[start + tag.len()..];
            value[..value.find('"').unwrap()].ends_with(name)
        });
        assert!(found, "no {tag} pointing at archived {name} in\n{xml}");
    }
    assert!(xml.contains(&format!(
        r#"<podcast:transcript url="{base}/files/missing.srt""#
    )));
    assert!(xml.contains(r#"type="application/json+chapters""#));
    assert!(!xml.contains("session=abc"));

    let republished = uguisu_core::feed::parse(xml.as_bytes()).expect("published feed is valid");
    assert_eq!(republished.items.len(), 2);
    let item = &republished.items[0];
    assert_eq!(item.guid, "rich-1");
    assert!(item.enclosure_url.as_deref().unwrap().starts_with(&archive));
    assert_eq!(item.enclosure_length, Some("fake audio 1.mp3".len() as i64));
    assert!(
        republished
            .namespaces
            .contains(&("custom".to_string(), "https://example.org/ns".to_string()))
    );

    // Attachments are part of the integrity check and are fetched again when damaged.
    let report = uguisu.verify().await.unwrap();
    assert_eq!((report.checked, report.ok), (5, 5));
    std::fs::write(uguisu.archive_path(&transcript.path), "bit rot").unwrap();
    let report = uguisu.verify().await.unwrap();
    assert_eq!(report.corrupt, vec![transcript.path.clone()]);
    assert_eq!(uguisu.stats().await.unwrap().damaged, 1);
    assert_eq!(uguisu.attachments(id).await.unwrap().len(), 2);
    uguisu.download_pending().await.unwrap();
    assert_eq!(uguisu.verify().await.unwrap().ok, 5);
    assert_eq!(uguisu.stats().await.unwrap().damaged, 0);
    assert_consistent(&uguisu).await;
}

/// A feed split into pages (RFC 5005): every page is read and kept, and a broken page fails
/// the check instead of making its episodes look removed.
#[tokio::test]
async fn paged_feeds_are_read_completely() {
    #[derive(serde::Deserialize)]
    struct Page {
        page: Option<u32>,
    }
    let broken = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/feed.xml",
        get({
            let base = base.clone();
            let broken = broken.clone();
            move |axum::extract::Query(query): axum::extract::Query<Page>| {
                let base = base.clone();
                let broken = broken.clone();
                async move {
                    let page = query.page.unwrap_or(1);
                    if page == 3 && broken.load(std::sync::atomic::Ordering::SeqCst) {
                        return Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
                    }
                    // Three pages; the last one links back to the first, which must not loop.
                    // Page 2 repeats an episode of page 1 and uses a relative link.
                    let (items, next) = match page {
                        1 => (
                            format!("{}{}", item(6, "Six"), item(5, "Five")),
                            format!("{base}/feed.xml?page=2"),
                        ),
                        2 => (
                            format!("{}{}{}", item(5, "Five"), item(4, "Four"), item(3, "Three")),
                            "feed.xml?page=3".to_string(),
                        ),
                        _ => (
                            format!("{}{}", item(2, "Two"), item(1, "One")),
                            format!("{base}/feed.xml"),
                        ),
                    };
                    let xml = format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom">
<channel><title>Paged Cast</title><link>https://example.org</link>
<atom:link rel="next" href="{}"/>
{items}</channel></rss>"#,
                        next.replace('&', "&amp;")
                    )
                    .replace("BASE", &base);
                    Ok(([(CONTENT_TYPE, "application/rss+xml")], xml))
                }
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();

    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    let titles: Vec<String> = uguisu
        .episodes(id)
        .await
        .unwrap()
        .into_iter()
        .map(|view| view.episode.title)
        .collect();
    assert_eq!(titles, ["Six", "Five", "Four", "Three", "Two", "One"]);
    let podcast = uguisu.podcast(id).await.unwrap().unwrap();
    let snapshots = uguisu.archive_path(&podcast.dir).join("feeds");
    assert_eq!(std::fs::read_dir(&snapshots).unwrap().count(), 3);

    // A page that fails: the check reports it and no episode is marked as removed.
    broken.store(true, std::sync::atomic::Ordering::SeqCst);
    let error = uguisu.refresh(id).await.unwrap_err();
    assert!(format!("{error:#}").contains("500"), "{error:#}");
    let summary = uguisu.podcast_summary(id).await.unwrap().unwrap();
    assert_eq!(summary.removed_count, 0);
    assert!(summary.podcast.last_fetch_error.is_some());

    // Back to normal: nothing changed, so nothing new is stored.
    broken.store(false, std::sync::atomic::Ordering::SeqCst);
    uguisu.refresh(id).await.unwrap();
    assert_eq!(uguisu.episodes(id).await.unwrap().len(), 6);
    assert_eq!(std::fs::read_dir(&snapshots).unwrap().count(), 3);
    assert_consistent(&uguisu).await;
}

/// An Atom feed as source: archived like any other feed and published as RSS.
#[tokio::test]
async fn atom_feeds_are_archived_and_published_as_rss() {
    let atom = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Atom Cast</title>
  <link href="https://example.org/"/>
  <entry>
    <id>urn:uuid:atom-1</id>
    <title>Only episode</title>
    <published>2024-01-02T10:00:00Z</published>
    <link rel="enclosure" href="BASE/audio/1.mp3" type="audio/mpeg" length="10"/>
    <content type="html">&lt;p&gt;Notes&lt;/p&gt;</content>
  </entry>
</feed>"#;
    let base = start_source(Arc::new(Mutex::new(atom.to_string()))).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();

    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 1);
    let episodes = uguisu.episodes(id).await.unwrap();
    let item_xml = metadata_of(&uguisu.archive_path(episodes[0].media_path.as_deref().unwrap()))
        .join("item.xml");
    assert!(
        std::fs::read_to_string(item_xml)
            .unwrap()
            .starts_with("<entry>"),
        "the original entry is kept as it was"
    );

    let podcast = uguisu.podcast(id).await.unwrap().unwrap();
    let published = uguisu.feed_episodes(id).await.unwrap();
    let xml = rss::build_feed(&podcast, &published, &[], "https://archive.example");
    assert_valid_feed(&xml);
    assert!(xml.contains("<rss version=\"2.0\""));
    let republished = uguisu_core::feed::parse(xml.as_bytes()).unwrap();
    assert_eq!(republished.title, "Atom Cast");
    assert_eq!(republished.items.len(), 1);
    let item = &republished.items[0];
    assert_eq!(item.guid, "urn:uuid:atom-1");
    assert_eq!(item.title, "Only episode");
    assert_eq!(item.description.as_deref(), Some("<p>Notes</p>"));
    assert_eq!(item.published_at, Some(1_704_189_600));
    assert!(
        item.enclosure_url
            .as_deref()
            .unwrap()
            .starts_with("https://archive.example/media/")
    );
    assert_consistent(&uguisu).await;
}

/// The address of the podcast's web page is enough: of the feeds it announces, the one with
/// episodes is added – not the blog feed listed first, nor the one that does not exist.
#[tokio::test]
async fn the_feed_is_found_from_the_web_page() {
    let base = start_source(Arc::new(Mutex::new(feed(&item(1, "First"))))).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();

    let id = uguisu.add_podcast(&format!("{base}/show")).await.unwrap();
    let podcast = uguisu.podcast(id).await.unwrap().unwrap();
    assert_eq!(podcast.title, "Test Cast");
    assert_eq!(podcast.feed_url, format!("{base}/feed.xml"));
    assert_eq!(
        uguisu
            .add_podcast(&format!("{base}/feed.xml"))
            .await
            .unwrap(),
        id,
        "page and feed address lead to the same podcast"
    );

    // Something that is neither a feed nor a page is refused with the parser's message.
    let error = uguisu
        .add_podcast(&format!("{base}/cover.png"))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("not valid XML"), "{error:#}");
}

/// A download that breaks off is continued where it stopped, not started again.
#[tokio::test]
async fn interrupted_downloads_are_continued() {
    use axum::body::{Body, Bytes};
    use axum::http::{HeaderMap, StatusCode, header};

    const AUDIO: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    // What each request asked for, as the `Range` header or "-" without one.
    let requests: Arc<Mutex<Vec<String>>> = Arc::default();
    let failures = Arc::new(Mutex::new(2u32));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let feed_xml = feed(&item(1, "First")).replace("BASE", &base);
    let app = Router::new()
        .route(
            "/feed.xml",
            get(move || {
                let xml = feed_xml.clone();
                async move { ([(CONTENT_TYPE, "application/rss+xml")], xml) }
            }),
        )
        .route(
            "/audio/{file}",
            get({
                let requests = requests.clone();
                let failures = failures.clone();
                move |headers: HeaderMap| {
                    let requests = requests.clone();
                    let failures = failures.clone();
                    async move {
                        let range = headers
                            .get(header::RANGE)
                            .map(|v| v.to_str().unwrap().to_string());
                        requests
                            .lock()
                            .unwrap()
                            .push(range.clone().unwrap_or_else(|| "-".into()));
                        let start: usize = match &range {
                            Some(range) => {
                                assert_eq!(headers[header::IF_RANGE], "\"v1\"");
                                range
                                    .trim_start_matches("bytes=")
                                    .trim_end_matches('-')
                                    .parse()
                                    .unwrap()
                            }
                            None => 0,
                        };
                        // The first two answers break off after ten bytes.
                        let fail = {
                            let mut left = failures.lock().unwrap();
                            let fail = *left > 0;
                            *left = left.saturating_sub(1);
                            fail
                        };
                        let end = if fail { start + 10 } else { AUDIO.len() };
                        let mut chunks: Vec<Result<Bytes, std::io::Error>> =
                            vec![Ok(Bytes::from_static(&AUDIO[start..end]))];
                        if fail {
                            chunks.push(Err(std::io::Error::other("connection lost")));
                        }
                        let mut response = axum::response::Response::new(Body::from_stream(
                            // The pause lets the bytes reach the client before the break.
                            futures_util::StreamExt::then(
                                futures_util::stream::iter(chunks),
                                |chunk| async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                    chunk
                                },
                            ),
                        ));
                        let headers = response.headers_mut();
                        headers.insert(CONTENT_TYPE, "audio/mpeg".parse().unwrap());
                        headers.insert(header::ETAG, "\"v1\"".parse().unwrap());
                        if range.is_some() {
                            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
                            let value =
                                format!("bytes {start}-{}/{}", AUDIO.len() - 1, AUDIO.len());
                            response
                                .headers_mut()
                                .insert(header::CONTENT_RANGE, value.parse().unwrap());
                        }
                        response
                    }
                }
            }),
        )
        .route(
            "/cover.png",
            get(|| async { ([(CONTENT_TYPE, "image/png")], "fake png") }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 1);

    assert_eq!(
        *requests.lock().unwrap(),
        ["-", "bytes=10-", "bytes=20-"],
        "each request continues after the bytes already received"
    );
    let episodes = uguisu.episodes(id).await.unwrap();
    let path = uguisu.archive_path(episodes[0].media_path.as_deref().expect("archived"));
    assert_eq!(std::fs::read(&path).unwrap(), AUDIO);
    assert_eq!(
        episodes[0].media_blake3.as_deref(),
        Some(blake3::hash(AUDIO).to_hex().as_str())
    );
    assert!(!metadata_of(&path).join("download.part").exists());
    assert!(!metadata_of(&path).join("download.part.json").exists());
    assert!(uguisu.verify().await.unwrap().corrupt.is_empty());
    assert_consistent(&uguisu).await;
}

/// A host that asks for a break gets it: the download is postponed by the time it named and
/// does not count as a failed attempt. Requests to one host keep their distance.
#[tokio::test]
async fn sources_are_treated_politely() {
    use axum::http::{StatusCode, header};

    let audio_requests = Arc::new(Mutex::new(0u32));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let feed_xml = feed(&format!("{}{}", item(2, "Second"), item(1, "First")))
        .replace("BASE", &base)
        .replace("<itunes:image href=\"", "<itunes:image href=\"x");
    let app = Router::new()
        .route(
            "/feed.xml",
            get(move || {
                let xml = feed_xml.clone();
                async move { ([(CONTENT_TYPE, "application/rss+xml")], xml) }
            }),
        )
        .route(
            "/audio/{file}",
            get({
                let audio_requests = audio_requests.clone();
                move || {
                    *audio_requests.lock().unwrap() += 1;
                    async {
                        (
                            StatusCode::TOO_MANY_REQUESTS,
                            [(header::RETRY_AFTER, "120")],
                        )
                    }
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::from_millis(300);
    cfg.download_concurrency = 1;
    let uguisu = Uguisu::open(cfg).await.unwrap();

    let started = std::time::Instant::now();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    uguisu.refresh(id).await.unwrap();
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(300),
        "the second request to the host waits for its slot"
    );

    uguisu.download_pending().await.unwrap();
    assert_eq!(
        *audio_requests.lock().unwrap(),
        1,
        "after the host asked for a break, the second episode is not even requested"
    );
    let now = uguisu_core::util::now();
    for view in uguisu.episodes(id).await.unwrap() {
        let episode = view.episode;
        assert_eq!(episode.download_attempts, 0, "a break is not a failure");
        let wait = episode.next_attempt_at - now;
        assert!((100..=121).contains(&wait), "postponed by {wait} seconds");
        assert!(
            episode
                .download_error
                .as_deref()
                .unwrap()
                .contains("asked to wait"),
        );
    }
}

/// Images shown in the show notes are archived, and the published notes show the copies.
#[tokio::test]
async fn images_in_show_notes_are_archived() {
    let notes = r#"<item><title>Pictures</title><guid>ep-1</guid>
<pubDate>Mon, 01 Jan 2024 10:00:00 +0000</pubDate>
<description><![CDATA[<p><img src="BASE/files/photo.png?w=600&amp;fit=1" alt="A photo">
<img src="BASE/files/missing.png"> <img src="BASE/files/pixel"></p>]]></description>
<enclosure url="BASE/audio/1.mp3" type="audio/mpeg" length="10"/></item>"#;
    let base = start_source(Arc::new(Mutex::new(feed(notes)))).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    uguisu.download_pending().await.unwrap();

    // The photo is archived; the missing file and the thing that is no image are not.
    let attachments = uguisu.attachments(id).await.unwrap();
    assert_eq!(attachments.len(), 1);
    let photo = &attachments[0];
    assert!(photo.file_name().starts_with("notes-image-"));
    assert!(photo.file_name().ends_with(".png"));
    assert_eq!(
        std::fs::read_to_string(uguisu.archive_path(&photo.path)).unwrap(),
        "content of photo.png"
    );

    let podcast = uguisu.podcast(id).await.unwrap().unwrap();
    let published = uguisu.feed_episodes(id).await.unwrap();
    let xml = rss::build_feed(
        &podcast,
        &published,
        &attachments,
        "https://archive.example",
    );
    assert_valid_feed(&xml);
    let archived = rss::attachment_url("https://archive.example", &podcast.feed_token, photo);
    assert!(
        xml.contains(&format!("<img src=\"{archived}\" alt=\"A photo\">")),
        "{xml}"
    );
    assert!(!xml.contains("photo.png?w=600"));
    assert!(
        xml.contains(&format!("{base}/files/missing.png")),
        "what could not be archived keeps its source address"
    );
    assert!(uguisu_core::feed::parse(xml.as_bytes()).is_ok());
    assert_consistent(&uguisu).await;
}

/// A feed behind a password: the credentials from the feed address also open the media files
/// on the same server, and appear nowhere in the archive, the published feed or messages.
#[tokio::test]
async fn feeds_with_credentials_are_archived_without_leaking_them() {
    use axum::http::{Request, StatusCode, header};

    // "me:secret" in Base64.
    const AUTHORIZED: &str = "Basic bWU6c2VjcmV0";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let feed_xml = feed(&item(1, "First")).replace("BASE", &base);
    let app = Router::new()
        .route(
            "/feed.xml",
            get(move || {
                let xml = feed_xml.clone();
                async move { ([(CONTENT_TYPE, "application/rss+xml")], xml) }
            }),
        )
        .route(
            "/audio/{file}",
            get(|| async { ([(CONTENT_TYPE, "audio/mpeg")], "private audio") }),
        )
        .route(
            "/cover.png",
            get(|| async { ([(CONTENT_TYPE, "image/png")], "fake png") }),
        )
        .layer(axum::middleware::from_fn(
            |request: Request<axum::body::Body>, next: axum::middleware::Next| async move {
                let authorized = request
                    .headers()
                    .get(header::AUTHORIZATION)
                    .is_some_and(|value| value == AUTHORIZED);
                if authorized {
                    Ok(next.run(request).await)
                } else {
                    Err(StatusCode::UNAUTHORIZED)
                }
            },
        ));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();

    // Without or with wrong credentials the feed is refused, and the message keeps quiet.
    assert!(
        uguisu
            .add_podcast(&format!("{base}/feed.xml"))
            .await
            .is_err()
    );
    let error = uguisu
        .add_podcast(&format!("http://me:wrong-pass@{address}/feed.xml"))
        .await
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("401"), "{message}");
    assert!(!message.contains("wrong-pass"), "{message}");

    let id = uguisu
        .add_podcast(&format!("http://me:secret@{address}/feed.xml"))
        .await
        .unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 1);
    let episodes = uguisu.episodes(id).await.unwrap();
    let media = uguisu.archive_path(episodes[0].media_path.as_deref().expect("archived"));
    assert_eq!(std::fs::read_to_string(media).unwrap(), "private audio");
    let podcast = uguisu.podcast(id).await.unwrap().unwrap();
    assert_eq!(podcast.cover_file.as_deref(), Some("cover.png"));

    // Nothing on disk besides the database knows the password.
    fn files(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files(&path, found);
            } else {
                found.push(path);
            }
        }
    }
    let mut archived = Vec::new();
    files(&uguisu.archive_dir(), &mut archived);
    assert!(archived.len() >= 5);
    for path in archived {
        let content = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
        assert!(!content.contains("secret"), "{}", path.display());
    }
    let published = uguisu.feed_episodes(id).await.unwrap();
    let xml = rss::build_feed(&podcast, &published, &[], "https://archive.example");
    assert_valid_feed(&xml);
    assert!(!xml.contains("secret"));
    assert_consistent(&uguisu).await;
}

/// The archive carries its format version, and a newer archive is not touched.
#[tokio::test]
async fn the_archive_states_its_format() {
    let data = tempfile::tempdir().unwrap();
    let marker = data.path().join("archive/archive.json");
    drop(Uguisu::open(Config::new(data.path())).await.unwrap());
    let content: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
    assert_eq!(content["format"], 5);
    // Opening again is fine and leaves the marker alone.
    drop(Uguisu::open(Config::new(data.path())).await.unwrap());

    std::fs::write(&marker, r#"{ "format": 99, "software": "Uguisu" }"#).unwrap();
    let error = Uguisu::open(Config::new(data.path()))
        .await
        .err()
        .expect("a newer archive must be refused");
    assert!(
        format!("{error:#}").contains("format version 99"),
        "{error:#}"
    );
}

/// `episode.json` records the episode's files with their checksums and whether the episode is
/// still in the feed; an archive from before that is brought up to date.
#[tokio::test]
async fn episode_files_describe_the_archive() {
    let two = format!(
        "{}{}",
        item(2, "Second").replace(
            "<guid>",
            "<podcast:transcript xmlns:podcast=\"https://podcastindex.org/namespace/1.0\" \
             url=\"BASE/files/two.vtt\" type=\"text/vtt\"/><guid>"
        ),
        item(1, "First")
    );
    let source: FeedBody = Arc::new(Mutex::new(feed(&two)));
    let base = start_source(source.clone()).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    uguisu.download_pending().await.unwrap();

    let read = |uguisu: &Uguisu, view: &uguisu_core::model::EpisodeView| -> serde_json::Value {
        let path = metadata_of(&uguisu.archive_path(view.media_path.as_deref().unwrap()))
            .join("episode.json");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    let episodes = uguisu.episodes(id).await.unwrap();
    let second = read(&uguisu, &episodes[0]);
    assert_eq!(second["guid"], "ep-2");
    assert_eq!(second["hash"], episodes[0].episode.meta_hash.as_str());
    assert!(second["removed"].is_null());
    assert!(second["first_seen"].is_string());
    let files = second["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["kind"], "media");
    assert_eq!(files[0]["name"], "2024-01-02 10.00 - Second.mp3");
    assert_eq!(files[0]["path"], "episodes/2024-01-02 10.00 - Second.mp3");
    assert_eq!(files[0]["type"], "audio/mpeg");
    assert_eq!(
        files[0]["blake3"],
        blake3::hash(b"fake audio 2.mp3").to_hex().as_str()
    );
    assert_eq!(files[0]["size"], 16);
    assert_eq!(files[1]["kind"], "transcript");
    assert_eq!(
        files[1]["blake3"],
        blake3::hash(b"content of two.vtt").to_hex().as_str()
    );
    assert_eq!(files[1]["source"], format!("{base}/files/two.vtt"));
    let revisions = second["revisions"].as_array().unwrap();
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0]["file"], "item.xml");
    assert_eq!(revisions[0]["hash"], second["hash"]);

    // What this installation decided about the podcast is on disk as well.
    let podcast = uguisu.podcast(id).await.unwrap().unwrap();
    let settings_path = uguisu.archive_path(&podcast.dir).join("uguisu.json");
    let settings = |path: &std::path::Path| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    assert_eq!(
        settings(&settings_path)["feed_token"],
        podcast.feed_token.as_str()
    );
    assert_eq!(settings(&settings_path)["keep_versions"], false);
    uguisu.set_options(id, true, true).await.unwrap();
    assert_eq!(settings(&settings_path)["keep_versions"], true);
    uguisu.regenerate_token(id).await.unwrap();
    assert_ne!(
        settings(&settings_path)["feed_token"],
        podcast.feed_token.as_str()
    );

    // An episode that leaves the feed is marked in its file, and unmarked when it returns.
    *source.lock().unwrap() = feed(&item(1, "First"));
    uguisu.refresh(id).await.unwrap();
    assert!(read(&uguisu, &episodes[0])["removed"].is_string());
    *source.lock().unwrap() = feed(&two);
    uguisu.refresh(id).await.unwrap();
    assert!(read(&uguisu, &episodes[0])["removed"].is_null());

    // A changed feed entry: the earlier state stays next to the current one.
    *source.lock().unwrap() = feed(&two.replace("Second", "Second, corrected"));
    uguisu.refresh(id).await.unwrap();
    let second = read(&uguisu, &episodes[0]);
    let revisions = second["revisions"].as_array().unwrap();
    assert_eq!(revisions.len(), 2);
    assert_eq!(revisions[1]["file"], "item.xml");
    let episode_dir = metadata_of(&uguisu.archive_path(episodes[0].media_path.as_deref().unwrap()));
    let earlier =
        std::fs::read_to_string(episode_dir.join(revisions[0]["file"].as_str().unwrap())).unwrap();
    assert!(earlier.contains("<title>Second</title>"));
    let current = std::fs::read_to_string(episode_dir.join("item.xml")).unwrap();
    assert!(current.contains("<title>Second, corrected</title>"));

    // An archive in the first format: its files are brought up to date once.
    std::fs::remove_file(&settings_path).unwrap();
    let marker = data.path().join("archive/archive.json");
    std::fs::write(&marker, r#"{ "format": 1, "software": "Uguisu" }"#).unwrap();
    let old = metadata_of(&uguisu.archive_path(episodes[1].media_path.as_deref().unwrap()))
        .join("episode.json");
    std::fs::write(&old, r#"{ "guid": "ep-1", "title": "First" }"#).unwrap();
    let before = uguisu.episodes(id).await.unwrap();
    assert_eq!(uguisu.upgrade_archive().await.unwrap(), 2);
    // Already named: nothing is renamed, also not the episode whose title changed since.
    let after = uguisu.episodes(id).await.unwrap();
    for (b, a) in before.iter().zip(&after) {
        assert_eq!(b.episode.dir, a.episode.dir);
        assert_eq!(b.media_path, a.media_path);
    }
    let verified = uguisu.verify().await.unwrap();
    assert_eq!(verified.ok, verified.checked);
    let first = read(&uguisu, &episodes[1]);
    assert_eq!(first["files"][0]["kind"], "media");
    assert!(
        first["files"][0]["path"]
            .as_str()
            .unwrap()
            .starts_with("episodes/")
    );
    assert!(settings_path.exists());
    assert_eq!(uguisu.upgrade_archive().await.unwrap(), 0);
    let content: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
    assert_eq!(content["format"], 5);
    assert_consistent(&uguisu).await;
}

/// The database is only an index: after losing it, a rebuild from the archive publishes the
/// very same feed.
#[tokio::test]
async fn the_index_is_rebuilt_from_the_archive() {
    let transcript = "<podcast:transcript xmlns:podcast=\"https://podcastindex.org/namespace/1.0\" \
                      url=\"BASE/files/two.vtt\" type=\"text/vtt\"/><guid>";
    let three = format!(
        "{}{}{}",
        item(3, "Third"),
        item(2, "Second").replace("<guid>", transcript),
        item(1, "First")
    );
    let source: FeedBody = Arc::new(Mutex::new(feed(&three)));
    let base = start_source(source.clone()).await;
    let data = tempfile::tempdir().unwrap();
    let config = || {
        let mut cfg = Config::new(data.path());
        cfg.allow_private_networks = true;
        cfg.min_free_space = 0;
        cfg.host_pause = std::time::Duration::ZERO;
        cfg
    };
    let uguisu = Uguisu::open(config()).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    uguisu.set_options(id, true, true).await.unwrap();
    uguisu.download_pending().await.unwrap();
    // History: one episode changes, one leaves the feed.
    *source.lock().unwrap() = feed(&format!(
        "{}{}",
        item(3, "Third, corrected"),
        item(2, "Second").replace("<guid>", transcript)
    ));
    uguisu.refresh(id).await.unwrap();

    let publish = |uguisu: Uguisu, id: i64| async move {
        let podcast = uguisu.podcast(id).await.unwrap().unwrap();
        let episodes = uguisu.feed_episodes(id).await.unwrap();
        let attachments = uguisu.attachments(id).await.unwrap();
        rss::build_feed(&podcast, &episodes, &attachments, "https://archive.example")
    };
    let before = publish(uguisu.clone(), id).await;
    assert!(before.contains("Third, corrected") && before.contains("ep-1"));
    assert!(
        before.contains("/a/"),
        "the transcript is published from the archive"
    );
    let revisions_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episode_revisions")
        .fetch_one(uguisu.pool())
        .await
        .unwrap();

    // A rebuild never touches an index that is in use.
    assert!(uguisu.reindex().await.is_err());

    // Lose the database.
    uguisu.pool().close().await;
    drop(uguisu);
    for name in ["uguisu.db", "uguisu.db-wal", "uguisu.db-shm"] {
        let _ = std::fs::remove_file(data.path().join(name));
    }
    let uguisu = Uguisu::open(config()).await.unwrap();
    assert!(uguisu.podcasts().await.unwrap().is_empty());

    let report = uguisu.reindex().await.unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!((report.podcasts, report.episodes), (1, 3));
    assert_eq!(report.files, 4, "three media files and a transcript");

    let id = uguisu.podcasts().await.unwrap()[0].podcast.id;
    let after = publish(uguisu.clone(), id).await;
    assert_eq!(
        before, after,
        "the published feed is the same, address for address"
    );

    let podcast = uguisu.podcast(id).await.unwrap().unwrap();
    assert!(podcast.keep_versions && podcast.include_removed);
    assert_eq!(podcast.cover_file.as_deref(), Some("cover.png"));
    let summary = uguisu.podcast_summary(id).await.unwrap().unwrap();
    assert_eq!(summary.removed_count, 1);
    let revisions_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episode_revisions")
        .fetch_one(uguisu.pool())
        .await
        .unwrap();
    assert_eq!(revisions_before, revisions_after);
    let snapshots: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM feed_snapshots")
        .fetch_one(uguisu.pool())
        .await
        .unwrap();
    assert_eq!(snapshots, 2);

    // The rebuilt index agrees with the files, and the next check of the feed changes nothing.
    let verified = uguisu.verify().await.unwrap();
    assert_eq!(verified.ok, verified.checked);
    uguisu.refresh(id).await.unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 0);
    assert_eq!(before, publish(uguisu.clone(), id).await);
    assert_consistent(&uguisu).await;
}

/// With the reserve of free disk space used up, downloads wait instead of filling the disk,
/// and waiting does not count against the episode.
#[tokio::test]
async fn downloads_wait_while_the_disk_is_full() {
    let base = start_source(Arc::new(Mutex::new(feed(&item(1, "First"))))).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.host_pause = std::time::Duration::ZERO;
    // More than any disk has free.
    cfg.min_free_space = u64::MAX / 2;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    assert!(uguisu.free_space().is_some());
    assert!(uguisu.space_is_low());

    // The feed itself is still archived.
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    uguisu.download_pending().await.unwrap();
    let episode = uguisu.episodes(id).await.unwrap().remove(0);
    assert!(episode.media_path.is_none());
    assert_eq!(episode.episode.download_attempts, 0);
    assert!(episode.episode.next_attempt_at > uguisu_core::util::now() + 3000);
    let error = episode.episode.download_error.unwrap();
    assert!(error.contains("not enough disk space"), "{error}");
}

/// Copies of the database: each is a complete, usable database, and only the newest are kept.
#[tokio::test]
async fn the_database_is_copied() {
    let base = start_source(Arc::new(Mutex::new(feed(&item(1, "First"))))).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    cfg.backups = 2;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();

    let mut copies = Vec::new();
    for _ in 0..3 {
        copies.push(uguisu.backup_database().await.unwrap());
        // The name carries the second.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    }
    assert!(!copies[0].exists(), "the oldest copy made room");
    assert!(copies[1].exists() && copies[2].exists());
    assert_eq!(
        std::fs::read_dir(data.path().join("backups"))
            .unwrap()
            .count(),
        2
    );

    // A copy put in the place of the database is a working database.
    let restored = tempfile::tempdir().unwrap();
    std::fs::copy(&copies[2], restored.path().join("uguisu.db")).unwrap();
    let from_copy = Uguisu::open(Config::new(restored.path())).await.unwrap();
    let podcasts = from_copy.podcasts().await.unwrap();
    assert_eq!(podcasts.len(), 1);
    assert_eq!(podcasts[0].episode_count, 1);
}

/// Repairing a damaged file: the same file from the source simply replaces it; if the source
/// has something else by now, the damaged copy is kept beside the new file.
#[tokio::test]
async fn a_damaged_file_is_not_lost_to_a_different_one() {
    let source: FeedBody = Arc::new(Mutex::new(feed(&item(1, "First"))));
    let base = start_source(source.clone()).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    uguisu.download_pending().await.unwrap();
    let media = uguisu.archive_path(
        uguisu.episodes(id).await.unwrap()[0]
            .media_path
            .as_deref()
            .unwrap(),
    );
    // What lies in the episode's metadata directory besides its texts.
    let names = |media: &std::path::Path| -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(metadata_of(media))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("media") || name.starts_with("damaged"))
            .collect();
        names.sort();
        names
    };

    // The source still has the same file: a plain repair.
    std::fs::write(&media, "bit rot").unwrap();
    assert_eq!(uguisu.verify().await.unwrap().corrupt.len(), 1);
    uguisu.download_pending().await.unwrap();
    assert_eq!(std::fs::read_to_string(&media).unwrap(), "fake audio 1.mp3");
    assert_eq!(names(&media), ["media.mp3.blake3"]);

    // The source has replaced the file in the meantime.
    std::fs::write(&media, "bit rot again").unwrap();
    assert_eq!(uguisu.verify().await.unwrap().corrupt.len(), 1);
    *source.lock().unwrap() = feed(&item(1, "First").replace("audio/1.mp3", "audio/9.mp3"));
    uguisu.refresh(id).await.unwrap();
    uguisu.download_pending().await.unwrap();
    assert_eq!(std::fs::read_to_string(&media).unwrap(), "fake audio 9.mp3");
    let kept = names(&media);
    assert_eq!(kept.len(), 2, "{kept:?}");
    let aside = kept
        .iter()
        .find(|name| name.starts_with("damaged-"))
        .expect("the damaged copy is kept");
    assert_eq!(
        std::fs::read_to_string(metadata_of(&media).join(aside)).unwrap(),
        "bit rot again"
    );
    let verified = uguisu.verify().await.unwrap();
    assert_eq!(verified.ok, verified.checked);
    assert_consistent(&uguisu).await;
}

/// A start date: earlier episodes are listed but not downloaded, do not count as outstanding,
/// and are fetched after all once the date is cleared.
#[tokio::test]
async fn episodes_before_the_start_date_are_not_downloaded() {
    let three = format!(
        "{}{}{}",
        item(3, "Third"),
        item(2, "Second"),
        item(1, "First")
    );
    let base = start_source(Arc::new(Mutex::new(feed(&three)))).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();

    // The episodes are from 1, 2 and 3 January 2024; start with the third.
    let from = uguisu_core::util::parse_rfc3339("2024-01-03T00:00:00Z").unwrap();
    let id = uguisu
        .add_podcast_from(&format!("{base}/feed.xml"), Some(from))
        .await
        .unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 1);
    let archived = |episodes: Vec<uguisu_core::model::EpisodeView>| -> Vec<bool> {
        episodes.iter().map(|e| e.media_path.is_some()).collect()
    };
    assert_eq!(
        archived(uguisu.episodes(id).await.unwrap()),
        [true, false, false]
    );
    let summary = uguisu.podcast_summary(id).await.unwrap().unwrap();
    assert_eq!((summary.episode_count, summary.pending_count), (3, 0));
    assert_eq!(uguisu.podcasts().await.unwrap()[0].pending_count, 0);

    // Moving the date back lets one more in; clearing it, the rest.
    uguisu
        .set_archive_from(id, Some(from - 86_400))
        .await
        .unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 1);
    uguisu.set_archive_from(id, None).await.unwrap();
    assert_eq!(uguisu.download_pending().await.unwrap(), 1);
    assert_eq!(
        archived(uguisu.episodes(id).await.unwrap()),
        [true, true, true]
    );
    // A later date removes nothing.
    uguisu
        .set_archive_from(id, Some(from + 86_400))
        .await
        .unwrap();
    assert_eq!(
        archived(uguisu.episodes(id).await.unwrap()),
        [true, true, true]
    );
    assert_eq!(
        uguisu.podcast(id).await.unwrap().unwrap().archive_from,
        Some(from + 86_400)
    );
}

/// Files downloaded earlier by some podcast app are taken into the archive: matched by the
/// name in the media address or by title, and what the feed no longer lists is kept on request.
#[tokio::test]
async fn existing_files_are_imported() {
    let two = format!("{}{}", item(2, "Second episode"), item(1, "First episode"));
    let base = start_source(Arc::new(Mutex::new(feed(&two)))).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();

    let collection = tempfile::tempdir().unwrap();
    std::fs::create_dir(collection.path().join("old")).unwrap();
    let write = |name: &str, content: &str| {
        std::fs::write(collection.path().join(name), content).unwrap();
    };
    write("1.mp3", "my copy of one"); // the name in the media address
    write("2024 - Second Episode (final).mp3", "my copy of two"); // the title
    write("old/Episode 0 - the pilot.mp3", "the lost pilot"); // not in the feed
    write("notes.txt", "not a media file");

    // Without asking for it, a file that fits no episode is left alone.
    let report = uguisu
        .import_directory(id, collection.path(), false)
        .await
        .unwrap();
    assert_eq!(report.matched.len(), 2, "{report:?}");
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    assert!(report.added.is_empty());

    let episodes = uguisu.episodes(id).await.unwrap();
    assert_eq!(episodes.len(), 2);
    for (view, content) in episodes.iter().zip(["my copy of two", "my copy of one"]) {
        let path = uguisu.archive_path(view.media_path.as_deref().expect("imported"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        assert!(metadata_of(&path).join("media.mp3.blake3").exists());
    }
    // Nothing is left to download, and the files verify.
    assert_eq!(uguisu.download_pending().await.unwrap(), 0);
    let verified = uguisu.verify().await.unwrap();
    assert_eq!((verified.checked, verified.ok), (2, 2));

    // Again, keeping the rest: the known files are recognised, the pilot becomes an episode.
    let report = uguisu
        .import_directory(id, collection.path(), true)
        .await
        .unwrap();
    assert_eq!(
        (report.known.len(), report.added.len()),
        (2, 1),
        "{report:?}"
    );
    let episodes = uguisu.episodes(id).await.unwrap();
    assert_eq!(episodes.len(), 3);
    let pilot = episodes
        .iter()
        .find(|view| view.episode.title == "Episode 0 - the pilot")
        .unwrap();
    assert!(
        pilot.episode.removed_at.is_some(),
        "marked as not in the feed"
    );
    assert!(
        collection.path().join("1.mp3").exists(),
        "the collection is untouched"
    );

    // The pilot is published with the others and survives the next check of the feed.
    uguisu.refresh(id).await.unwrap();
    let podcast = uguisu.podcast(id).await.unwrap().unwrap();
    let published = uguisu.feed_episodes(id).await.unwrap();
    let xml = rss::build_feed(&podcast, &published, &[], "https://archive.example");
    assert_valid_feed(&xml);
    let republished = uguisu_core::feed::parse(xml.as_bytes()).unwrap();
    assert_eq!(republished.items.len(), 3);
    assert!(xml.contains("Episode 0 - the pilot"));
    assert_consistent(&uguisu).await;
}

/// Titles and show notes of the whole archive can be searched.
#[tokio::test]
async fn the_archive_is_searchable() {
    let notes = |n: u32, title: &str, text: &str| {
        item(n, title).replace(
            "<guid>",
            &format!("<description><![CDATA[<p>{text}</p>]]></description><guid>"),
        )
    };
    let source: FeedBody = Arc::new(Mutex::new(feed(&format!(
        "{}{}",
        notes(
            2,
            "Nightingales at dusk",
            "A <strong>recording</strong> from the K&ouml;nigsforst, with café."
        ),
        notes(
            1,
            "Warblers",
            "The bush warbler is called uguisu; \"quoted\" AND (odd) *syntax."
        ),
    ))));
    let base = start_source(source.clone()).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();

    let titles = |uguisu: Uguisu, query: &'static str| async move {
        uguisu
            .search_episodes(query, 20)
            .await
            .unwrap()
            .into_iter()
            .map(|hit| hit.title)
            .collect::<Vec<_>>()
    };
    assert_eq!(titles(uguisu.clone(), "warbler").await, ["Warblers"]);
    assert_eq!(
        titles(uguisu.clone(), "night").await,
        ["Nightingales at dusk"],
        "a beginning"
    );
    assert_eq!(
        titles(uguisu.clone(), "recording dusk").await,
        ["Nightingales at dusk"]
    );
    assert_eq!(
        titles(uguisu.clone(), "CAFE").await,
        ["Nightingales at dusk"],
        "accents and case"
    );
    assert!(
        titles(uguisu.clone(), "warbler nightingales")
            .await
            .is_empty(),
        "every word"
    );
    assert!(
        titles(uguisu.clone(), "strong").await.is_empty(),
        "markup is not indexed"
    );
    // Nothing a person types is read as query syntax.
    for odd in ["\"quoted", "AND (odd) *", "a:b NEAR(x y)", "   ", "-"] {
        uguisu.search_episodes(odd, 20).await.unwrap();
    }
    let hit = &uguisu.search_episodes("uguisu", 20).await.unwrap()[0];
    assert_eq!(hit.podcast_title, "Test Cast");
    assert!(
        hit.snippet.contains("\u{1}uguisu\u{2}"),
        "{:?}",
        hit.snippet
    );

    // A changed entry is found by its new words; a removed podcast is not found at all.
    *source.lock().unwrap() = feed(&notes(1, "Warblers", "Now about wrens."));
    uguisu.refresh(id).await.unwrap();
    assert_eq!(titles(uguisu.clone(), "wrens").await, ["Warblers"]);
    assert!(titles(uguisu.clone(), "uguisu").await.is_empty());
    uguisu.remove_podcast(id, false).await.unwrap();
    assert!(titles(uguisu.clone(), "wrens").await.is_empty());
}

#[tokio::test]
async fn problems_are_reported_to_a_webhook() {
    // The receiver keeps every document it is sent.
    let received: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let receiver = format!("http://{}/hook/secret", listener.local_addr().unwrap());
    let sink = received.clone();
    let app = Router::new().route(
        "/hook/secret",
        axum::routing::post(move |body: String| {
            let sink = sink.clone();
            async move {
                sink.lock()
                    .unwrap()
                    .push(serde_json::from_str(&body).unwrap())
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let events = || -> Vec<String> {
        received
            .lock()
            .unwrap()
            .iter()
            .map(|document| document["event"].as_str().unwrap().to_string())
            .collect()
    };

    let good = feed(&item_with_file(1, "1.mp3"));
    let source_feed: FeedBody = Arc::new(Mutex::new(good.clone()));
    let base = start_source(source_feed.clone()).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    cfg.webhook_url = Some(receiver);
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    uguisu.download_pending().await.unwrap();
    assert!(events().is_empty());

    // A feed that fails is reported once, at the third failure in a row.
    *source_feed.lock().unwrap() = "this is not a feed".to_string();
    for _ in 0..2 {
        assert!(uguisu.refresh(id).await.is_err());
    }
    assert!(events().is_empty());
    for _ in 0..3 {
        assert!(uguisu.refresh(id).await.is_err());
    }
    assert_eq!(events(), ["feed.failing"]);
    {
        let documents = received.lock().unwrap();
        let document = &documents[0];
        assert_eq!(document["podcast"]["id"], id);
        assert!(document["text"].as_str().unwrap().contains("3 times"));
        assert!(document["error"].as_str().is_some());
        assert!(document["time"].as_str().unwrap().ends_with('Z'));
    }

    // … and once more when it works again.
    *source_feed.lock().unwrap() = good;
    uguisu.refresh(id).await.unwrap();
    uguisu.refresh(id).await.unwrap();
    assert_eq!(events(), ["feed.failing", "feed.recovered"]);

    // A damaged file is reported by the check that finds it.
    let file = uguisu.episodes(id).await.unwrap()[0]
        .media_path
        .clone()
        .unwrap();
    std::fs::write(uguisu.archive_path(&file), "bit rot").unwrap();
    uguisu.verify().await.unwrap();
    assert_eq!(events().last().unwrap(), "archive.damaged");
    {
        let documents = received.lock().unwrap();
        let document = documents.last().unwrap();
        assert_eq!(document["damaged"], 1);
        assert_eq!(document["damaged_files"][0], file);
    }

    uguisu.send_test_notification().await.unwrap();
    assert_eq!(events().last().unwrap(), "test");
    assert_eq!(uguisu.webhook_host().as_deref(), Some("127.0.0.1"));
}

#[tokio::test]
async fn a_webhook_that_does_not_answer_stops_nothing() {
    let source_feed: FeedBody = Arc::new(Mutex::new(feed(&item_with_file(1, "1.mp3"))));
    let base = start_source(source_feed).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    // Nothing listens here, and the path would be a secret.
    cfg.webhook_url = Some("http://127.0.0.1:9/hook/secret-token".to_string());
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    uguisu.download_pending().await.unwrap();
    let file = uguisu.episodes(id).await.unwrap()[0]
        .media_path
        .clone()
        .unwrap();
    std::fs::write(uguisu.archive_path(&file), "bit rot").unwrap();
    assert_eq!(uguisu.verify().await.unwrap().corrupt, vec![file]);

    let error = uguisu.send_test_notification().await.unwrap_err();
    assert!(!format!("{error:#}").contains("secret-token"), "{error:#}");
    assert!(format!("{error:#}").contains("could not be reached"));

    let mut cfg = Config::new(data.path());
    cfg.webhook_url = Some("ftp://example.org/".to_string());
    assert!(Uguisu::open(cfg).await.is_err());
}

#[tokio::test]
async fn new_podcasts_start_with_the_chosen_options() {
    use uguisu_core::model::NewPodcastDefaults;

    let old = "<item><title>Old</title><guid>old</guid>\
        <pubDate>Mon, 01 Jan 2001 00:00:00 +0000</pubDate>\
        <enclosure url=\"BASE/audio/old.mp3\" length=\"1\" type=\"audio/mpeg\"/></item>";
    let source_feed: FeedBody = Arc::new(Mutex::new(feed(old)));
    let base = start_source(source_feed).await;
    let data = tempfile::tempdir().unwrap();
    let config = || {
        let mut cfg = Config::new(data.path());
        cfg.allow_private_networks = true;
        cfg.min_free_space = 0;
        cfg.host_pause = std::time::Duration::ZERO;
        cfg
    };
    let uguisu = Uguisu::open(config()).await.unwrap();

    // Out of the box: removed episodes stay published, nothing else.
    assert_eq!(
        uguisu.new_podcast_defaults().await.unwrap(),
        NewPodcastDefaults {
            include_removed: true,
            keep_versions: false,
            only_new: false
        }
    );

    let chosen = NewPodcastDefaults {
        include_removed: false,
        keep_versions: true,
        only_new: true,
    };
    uguisu.set_new_podcast_defaults(chosen).await.unwrap();
    // The address of the feed over all podcasts shares the file and must survive.
    let token = uguisu.combined_feed_token().await.unwrap();
    uguisu.set_new_podcast_defaults(chosen).await.unwrap();
    assert_eq!(uguisu.combined_feed_token().await.unwrap(), token);

    // An imported list follows all three options.
    let report = uguisu.import_feeds(&[format!("{base}/feed.xml")]).await;
    assert_eq!(report.added, 1);
    let podcast = uguisu.podcasts().await.unwrap().remove(0).podcast;
    assert!(!podcast.include_removed);
    assert!(podcast.keep_versions);
    assert!(podcast.archive_from.is_some());
    uguisu.download_pending().await.unwrap();
    assert_eq!(
        uguisu.stats().await.unwrap().archived,
        0,
        "the old episode is skipped"
    );

    // A rebuilt index finds the options in the archive.
    uguisu.pool().close().await;
    drop(uguisu);
    for name in ["uguisu.db", "uguisu.db-wal", "uguisu.db-shm"] {
        let _ = std::fs::remove_file(data.path().join(name));
    }
    let uguisu = Uguisu::open(config()).await.unwrap();
    uguisu.reindex().await.unwrap();
    assert_eq!(uguisu.new_podcast_defaults().await.unwrap(), chosen);
    assert_eq!(uguisu.combined_feed_token().await.unwrap(), token);
}

#[tokio::test]
async fn transcripts_are_searchable() {
    let with_transcript = item_with_file(1, "1.mp3").replace(
        "<guid>",
        "<podcast:transcript xmlns:podcast=\"https://podcastindex.org/namespace/1.0\" \
         url=\"BASE/files/speakers.html\" type=\"text/html\"/>\
         <podcast:transcript xmlns:podcast=\"https://podcastindex.org/namespace/1.0\" \
         url=\"BASE/files/talk.vtt\" type=\"text/vtt\"/><guid>",
    );
    let source_feed: FeedBody = Arc::new(Mutex::new(feed(&format!(
        "{}{}",
        item_with_file(2, "2.mp3"),
        with_transcript
    ))));
    let base = start_source(source_feed.clone()).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = std::time::Duration::ZERO;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();

    // The word is spoken, but written nowhere in the feed.
    assert!(
        uguisu
            .search_episodes("bittern", 10)
            .await
            .unwrap()
            .is_empty()
    );
    uguisu.download_pending().await.unwrap();
    let hits = uguisu.search_episodes("bittern", 10).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert!(
        hits[0].snippet.contains("\u{1}bittern\u{2}"),
        "{}",
        hits[0].snippet
    );
    // Time codes, cue numbers and speaker tags are not part of the text.
    assert!(uguisu.search_episodes("00", 10).await.unwrap().is_empty());
    assert!(uguisu.search_episodes("Ada", 10).await.unwrap().is_empty());
    // The same transcript is also offered as a web page, listed first. The format that keeps
    // the words apart from everything else is the one that is indexed.
    assert!(
        uguisu
            .search_episodes("speakers", 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        uguisu
            .search_episodes("marshland wal", 10)
            .await
            .unwrap()
            .len(),
        1
    );

    // A change in the feed re-indexes titles and notes; the transcript stays findable.
    let changed = source_feed
        .lock()
        .unwrap()
        .replace("Episode 1", "Episode one");
    assert_ne!(
        changed,
        *source_feed.lock().unwrap(),
        "the test feed has such a title"
    );
    *source_feed.lock().unwrap() = changed;
    uguisu.refresh(id).await.unwrap();
    assert_eq!(
        uguisu.search_episodes("bittern", 10).await.unwrap().len(),
        1
    );

    // A lost index is rebuilt from the archived files.
    sqlx::query("DELETE FROM episode_search")
        .execute(uguisu.pool())
        .await
        .unwrap();
    uguisu.sync_search_index().await.unwrap();
    assert_eq!(
        uguisu.search_episodes("bittern", 10).await.unwrap().len(),
        1
    );
    assert_consistent(&uguisu).await;
}

/// Copies a directory with everything in it.
fn copy_directory(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Archives written by released versions keep working. The fixtures are real data
/// directories, made with the released program: a podcast with two episodes and a transcript.
#[tokio::test]
async fn archives_of_released_versions_are_upgraded() {
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut versions: Vec<String> = std::fs::read_dir(&fixtures)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    versions.sort();
    assert_eq!(versions, ["0.3.0", "0.4.0"]);

    for version in versions {
        let data = tempfile::tempdir().unwrap();
        copy_directory(&fixtures.join(&version), data.path());
        let config = || {
            let mut cfg = Config::new(data.path());
            cfg.min_free_space = 0;
            cfg
        };

        // The database is migrated on opening.
        let uguisu = Uguisu::open(config()).await.unwrap();
        let podcasts = uguisu.podcasts().await.unwrap();
        assert_eq!(podcasts.len(), 1, "{version}");
        let podcast = &podcasts[0].podcast;
        assert_eq!(podcast.title, "Fixture Cast");
        assert_eq!(podcasts[0].archived_count, 2, "{version}");

        // Every file still matches the checksum recorded back then.
        let report = uguisu.verify().await.unwrap();
        assert_eq!((report.checked, report.ok), (3, 3), "{version}");

        // The feed is published under the address it had.
        let published = uguisu.feed_episodes(podcast.id).await.unwrap();
        assert_eq!(published.len(), 2, "{version}");
        let xml = rss::build_feed(podcast, &published, &[], "https://archive.example");
        assert_valid_feed(&xml);
        assert!(xml.contains(&podcast.feed_token));
        let token = podcast.feed_token.clone();
        let podcast_id = podcast.id;

        // What newer versions added works on the old data: search, also in the transcript.
        uguisu.sync_search_index().await.unwrap();
        assert_eq!(uguisu.search_episodes("heron", 5).await.unwrap().len(), 1);
        assert_eq!(uguisu.search_episodes("bittern", 5).await.unwrap().len(), 1);

        // The old layout alone is enough, too: without the database everything is found again.
        let lost = tempfile::tempdir().unwrap();
        copy_directory(&fixtures.join(&version), lost.path());
        std::fs::remove_file(lost.path().join("uguisu.db")).unwrap();
        let rebuilt = Uguisu::open(Config::new(lost.path())).await.unwrap();
        rebuilt.reindex().await.unwrap();
        let podcasts = rebuilt.podcasts().await.unwrap();
        assert_eq!(podcasts[0].archived_count, 2, "{version}");
        assert_eq!(podcasts[0].podcast.feed_token, token, "{version}");

        // An earlier run of the move to named directories stopped after renaming the podcast's
        // directory, before anything was recorded.
        let archive = data.path().join("archive");
        std::fs::rename(
            archive.join("fixture-cast-1e062c34"),
            archive.join("Fixture Author - Fixture Cast"),
        )
        .unwrap();

        // The move to named directories (format 5) finishes the job.
        assert_eq!(uguisu.upgrade_archive().await.unwrap(), 2, "{version}");
        let podcast_dir = archive.join("Fixture Author - Fixture Cast");
        let listed = |dir: &str| -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(podcast_dir.join(dir))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let mut top: Vec<String> = std::fs::read_dir(&archive)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        top.sort();
        assert_eq!(
            top,
            ["Fixture Author - Fixture Cast", "archive.json"],
            "{version}"
        );
        let episodes = listed("episodes");
        assert_eq!(episodes.len(), 2, "{version}: {episodes:?}");
        assert!(
            episodes
                .iter()
                .all(|name| name.ends_with(".mp3") && name.starts_with("2024-01-0")),
            "{version}: only the media files, named by time and title: {episodes:?}"
        );
        let metadata = listed("metadata");
        assert_eq!(metadata.len(), 2, "{version}: {metadata:?}");
        for name in &metadata {
            let dir = podcast_dir.join("metadata").join(name);
            assert!(dir.join("episode.json").exists(), "{version}: {name}");
            assert!(dir.join("item.xml").exists(), "{version}: {name}");
            // The checksum names the media file the way `b3sum -c` finds it from here.
            let line = std::fs::read_to_string(dir.join("media.mp3.blake3")).unwrap();
            let (hash, file) = line.trim_end().split_once("  ").unwrap();
            let media = std::fs::read(dir.join(file)).unwrap();
            assert_eq!(
                blake3::hash(&media).to_hex().as_str(),
                hash,
                "{version}: {name}"
            );
            assert!(!dir.join("media.mp3").exists(), "{version}: {name}");
        }
        assert!(
            metadata.iter().any(
                |name| std::fs::read_dir(podcast_dir.join("metadata").join(name))
                    .unwrap()
                    .any(|e| e
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("transcript-"))
            ),
            "{version}: the transcript moved with the episode"
        );
        let report = uguisu.verify().await.unwrap();
        assert_eq!((report.checked, report.ok), (3, 3), "{version}");
        let podcast = uguisu.podcast(podcast_id).await.unwrap().unwrap();
        let published = uguisu.feed_episodes(podcast_id).await.unwrap();
        assert_eq!(
            rss::build_feed(&podcast, &published, &[], "https://archive.example"),
            xml,
            "{version}: the published feed does not change"
        );
        assert_eq!(uguisu.upgrade_archive().await.unwrap(), 0, "{version}");

        // A copy of the database from before the move, put back onto the moved archive (a
        // daily copy, a restored container): it is brought along at the next start.
        uguisu.pool().close().await;
        drop(uguisu);
        for name in ["uguisu.db-wal", "uguisu.db-shm"] {
            let _ = std::fs::remove_file(data.path().join(name));
        }
        std::fs::copy(
            fixtures.join(&version).join("uguisu.db"),
            data.path().join("uguisu.db"),
        )
        .unwrap();
        let uguisu = Uguisu::open(config()).await.unwrap();
        assert_eq!(uguisu.upgrade_archive().await.unwrap(), 2, "{version}");
        assert_eq!(uguisu.verify().await.unwrap().ok, 3, "{version}");
        assert_consistent(&uguisu).await;
        assert_eq!(uguisu.download_pending().await.unwrap(), 0, "{version}");
        let podcast = uguisu.podcast(podcast_id).await.unwrap().unwrap();
        let published = uguisu.feed_episodes(podcast_id).await.unwrap();
        assert_eq!(
            rss::build_feed(&podcast, &published, &[], "https://archive.example"),
            xml,
            "{version}: an old database on a moved archive"
        );
        assert_eq!(uguisu.upgrade_archive().await.unwrap(), 0, "{version}");

        // And the new layout alone is enough: without the database everything is found again.
        uguisu.pool().close().await;
        drop(uguisu);
        for name in ["uguisu.db", "uguisu.db-wal", "uguisu.db-shm"] {
            let _ = std::fs::remove_file(data.path().join(name));
        }
        let uguisu = Uguisu::open(config()).await.unwrap();
        uguisu.reindex().await.unwrap();
        let podcasts = uguisu.podcasts().await.unwrap();
        assert_eq!(podcasts[0].archived_count, 2, "{version}");
        assert_eq!(podcasts[0].podcast.feed_token, token, "{version}");
        let published = uguisu.feed_episodes(podcasts[0].podcast.id).await.unwrap();
        assert_eq!(
            rss::build_feed(
                &podcasts[0].podcast,
                &published,
                &[],
                "https://archive.example"
            ),
            xml,
            "{version}: the rebuilt index publishes the same feed"
        );
        assert_eq!(uguisu.verify().await.unwrap().ok, 3, "{version}");
        assert_consistent(&uguisu).await;
        uguisu.sync_search_index().await.unwrap();
        assert_eq!(uguisu.search_episodes("bittern", 5).await.unwrap().len(), 1);
    }
}

/// An archive with `count` downloaded episodes.
async fn small_archive(count: u32, webhook: Option<String>) -> (tempfile::TempDir, Uguisu, i64) {
    let items: String = (1..=count)
        .map(|n| item_with_file(n, &format!("{n}.mp3")))
        .collect();
    let base = start_source(Arc::new(Mutex::new(feed(&items)))).await;
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.allow_private_networks = true;
    cfg.min_free_space = 0;
    cfg.host_pause = Duration::ZERO;
    cfg.webhook_url = webhook;
    let uguisu = Uguisu::open(cfg).await.unwrap();
    let id = uguisu
        .add_podcast(&format!("{base}/feed.xml"))
        .await
        .unwrap();
    uguisu.download_pending().await.unwrap();
    (data, uguisu, id)
}

async fn media_paths(uguisu: &Uguisu) -> Vec<String> {
    sqlx::query_scalar("SELECT path FROM media_files ORDER BY path")
        .fetch_all(uguisu.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn the_quick_check_finds_lost_and_cut_files() {
    let (_data, uguisu, _) = small_archive(3, None).await;
    sqlx::query("UPDATE media_files SET verified_at = 1000")
        .execute(uguisu.pool())
        .await
        .unwrap();
    let result = uguisu.check(CheckKind::Files).await;
    assert_eq!((result.checked, result.problems), (3, 0));
    // It does not stand in for the checksum check, which still finds every file due.
    let untouched: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_files WHERE verified_at = 1000")
            .fetch_one(uguisu.pool())
            .await
            .unwrap();
    assert_eq!(untouched, 3);

    let files = media_paths(&uguisu).await;
    std::fs::remove_file(uguisu.archive_path(&files[0])).unwrap();
    std::fs::write(uguisu.archive_path(&files[1]), "cut").unwrap();
    let result = uguisu.check(CheckKind::Files).await;
    assert_eq!(result.problems, 2, "{:?}", result.findings);
    assert_eq!(uguisu.stats().await.unwrap().damaged, 2);

    // Both are downloaded again, and the check is content.
    uguisu.download_pending().await.unwrap();
    assert_eq!(uguisu.check(CheckKind::Files).await.problems, 0);
    assert_eq!(uguisu.stats().await.unwrap().damaged, 0);
}

/// A network share that is not mounted leaves an empty directory. Nothing may be taken for lost
/// then: the whole archive would be downloaded again.
#[tokio::test]
async fn an_absent_archive_is_not_a_lost_one() {
    for (episodes, marker) in [(6, true), (6, false), (1, true), (1, false)] {
        let (data, uguisu, _) = small_archive(episodes, None).await;
        let archive = uguisu.archive_dir();
        let elsewhere = data.path().join("elsewhere");
        std::fs::rename(&archive, &elsewhere).unwrap();
        std::fs::create_dir(&archive).unwrap();
        if marker {
            // Uguisu was started meanwhile and took the directory for a new archive.
            std::fs::copy(elsewhere.join("archive.json"), archive.join("archive.json")).unwrap();
        }
        for kind in [
            CheckKind::Files,
            CheckKind::Records,
            CheckKind::Unknown,
            CheckKind::Content,
        ] {
            let result = uguisu.check(kind).await;
            assert!(result.error.unwrap().contains("mounted"), "{kind:?}");
            assert_eq!(result.problems, 0);
        }
        assert_eq!(uguisu.stats().await.unwrap().damaged, 0);

        std::fs::remove_dir_all(&archive).unwrap();
        std::fs::rename(&elsewhere, &archive).unwrap();
        let result = uguisu.check(CheckKind::Files).await;
        assert_eq!((result.error, result.problems), (None, 0));
    }
}

#[tokio::test]
async fn the_database_check_reads_the_newest_copy() {
    let (data, uguisu, _) = small_archive(1, None).await;
    let result = uguisu.check(CheckKind::Database).await;
    assert_eq!(
        result.findings,
        ["backups/: there is no copy of the database"]
    );

    let copy = uguisu.backup_database().await.unwrap();
    let result = uguisu.check(CheckKind::Database).await;
    assert_eq!((result.checked, result.problems), (2, 0), "{result:?}");
    // The check leaves nothing next to the copy.
    assert_eq!(
        std::fs::read_dir(data.path().join("backups"))
            .unwrap()
            .count(),
        1
    );

    let sound = std::fs::read(&copy).unwrap();
    let mut broken = sound.clone();
    let middle = broken.len() / 2;
    broken[4096..middle].fill(0xff);
    std::fs::write(&copy, broken).unwrap();
    let result = uguisu.check(CheckKind::Database).await;
    assert!(result.problems > 0);
    assert!(result.findings[0].starts_with("backups/uguisu-"));
    std::fs::write(&copy, "").unwrap();
    assert_eq!(uguisu.check(CheckKind::Database).await.problems, 1);
}

#[tokio::test]
async fn descriptive_files_are_compared_with_the_database() {
    let (_data, uguisu, id) = small_archive(3, None).await;
    let files = media_paths(&uguisu).await;
    let metadata: Vec<_> = files
        .iter()
        .map(|file| metadata_of(&uguisu.archive_path(file)))
        .collect();
    std::fs::remove_file(metadata[0].join("item.xml")).unwrap();
    std::fs::write(metadata[1].join("episode.json"), "{ cut").unwrap();
    std::fs::write(metadata[2].join("media.mp3.blake3"), "0000  elsewhere\n").unwrap();
    let dir = uguisu.podcast(id).await.unwrap().unwrap().dir;
    std::fs::write(
        uguisu.archive_path(&format!("{dir}/uguisu.json")),
        r#"{ "feed_token": "another" }"#,
    )
    .unwrap();

    let result = uguisu.check(CheckKind::Records).await;
    let ends = [
        "uguisu.json: does not match the database",
        "item.xml: missing",
        "episode.json: not readable as JSON",
        "media.mp3.blake3: does not match the database",
    ];
    assert_eq!(result.findings.len(), ends.len(), "{:?}", result.findings);
    for end in ends {
        assert!(
            result.findings.iter().any(|found| found.ends_with(end)),
            "{end}"
        );
    }
}

#[tokio::test]
async fn unknown_files_are_listed_and_left_alone() {
    let (_data, uguisu, id) = small_archive(1, None).await;
    let dir = uguisu.podcast(id).await.unwrap().unwrap().dir;
    let archive = uguisu.archive_dir();
    let put = |path: &str, days: u64| {
        let path = archive.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "x").unwrap();
        let time = std::time::SystemTime::now() - Duration::from_secs(days * 24 * 3600);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(time).unwrap();
    };
    put("stray.txt", 1);
    put("Removed show/episodes/a.mp3", 1);
    put("Removed show/episodes/b.mp3", 1);
    put(&format!("{dir}/episodes/extra.mp3"), 1);
    put(&format!("{dir}/episodes/old.mp3.part"), 8);
    // Work in progress, and what storage devices leave behind.
    put(&format!("{dir}/episodes/new.mp3.part"), 1);
    put("@eaDir/x", 1);
    put(&format!("{dir}/.DS_Store"), 1);

    let result = uguisu.unknown_files(Duration::ZERO).await.unwrap();
    let mut expected = vec![
        "Removed show/".to_string(),
        format!("{dir}/episodes/extra.mp3"),
        format!("{dir}/episodes/old.mp3.part"),
        "stray.txt".to_string(),
    ];
    let mut found = result.findings.clone();
    expected.sort();
    found.sort();
    assert_eq!(found, expected);
    assert!(archive.join("stray.txt").exists());

    // The regular check passes over what is only just there: the new directory, not the files.
    let result = uguisu.check(CheckKind::Unknown).await;
    assert_eq!(result.problems, 3, "{:?}", result.findings);
}

#[tokio::test]
async fn intervals_survive_a_rebuilt_database() {
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(data.path());
    cfg.verify_interval = None;
    let uguisu = Uguisu::open(cfg.clone()).await.unwrap();
    let mut schedule = uguisu.check_schedule().await.unwrap();
    assert_eq!(
        CheckKind::ALL.map(|kind| schedule.days(kind)),
        [1, 7, 7, 30, 0]
    );
    schedule.set(CheckKind::Content, 90);
    schedule.set(CheckKind::Files, 0);
    uguisu.set_check_schedule(&schedule).await.unwrap();
    uguisu.pool().close().await;
    std::fs::remove_file(data.path().join("uguisu.db")).unwrap();
    let uguisu = Uguisu::open(cfg).await.unwrap();
    assert_eq!(uguisu.check_schedule().await.unwrap(), schedule);
}

#[tokio::test]
async fn findings_of_checks_are_reported_once() {
    let received: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let receiver = format!("http://{}/", listener.local_addr().unwrap());
    let sink = received.clone();
    let app = Router::new().route(
        "/",
        axum::routing::post(move |body: String| async move {
            let document = serde_json::from_str(&body).unwrap();
            sink.lock().unwrap().push(document);
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (data, uguisu, _) = small_archive(1, Some(receiver)).await;

    uguisu.check(CheckKind::Database).await;
    uguisu.check(CheckKind::Database).await;
    std::fs::rename(uguisu.archive_dir(), data.path().join("elsewhere")).unwrap();
    uguisu.check(CheckKind::Files).await;
    uguisu.check(CheckKind::Files).await;
    let documents = received.lock().unwrap();
    let events: Vec<_> = documents
        .iter()
        .map(|document| (document["event"].as_str(), document["check"].as_str()))
        .collect();
    assert_eq!(
        events,
        [
            (Some("check.problems"), Some("database")),
            (Some("check.failed"), Some("files")),
        ]
    );
}
