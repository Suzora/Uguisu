//! The latest log lines of Uguisu itself, kept in memory for the status page.
//!
//! Only lines at level info and above from Uguisu's own code are kept, whatever `RUST_LOG`
//! says: lines of the libraries underneath can carry full addresses and are of no use on the
//! page. User names and passwords in addresses are removed once more before a line is kept.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Mutex;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

/// How many lines are kept.
const LINES: usize = 200;
/// Longer lines are cut.
const LINE_CHARS: usize = 500;

/// The lines logged since the start, up to [`LINES`].
pub static LOGBOOK: Logbook = Logbook::new();

/// One log line.
#[derive(Debug, Clone)]
pub struct LogLine {
    /// Seconds since 1970.
    pub at: i64,
    pub level: Level,
    pub text: String,
}

pub struct Logbook {
    lines: Mutex<VecDeque<LogLine>>,
}

impl Logbook {
    const fn new() -> Self {
        Self {
            lines: Mutex::new(VecDeque::new()),
        }
    }

    /// Keeps a line, dropping the oldest when the book is full.
    pub fn push(&self, level: Level, text: &str) {
        let mut text = scrub(text);
        if let Some((cut, _)) = text.char_indices().nth(LINE_CHARS) {
            text.truncate(cut);
            text.push('…');
        }
        let mut lines = self.lines.lock().unwrap();
        if lines.len() == LINES {
            lines.pop_front();
        }
        lines.push_back(LogLine {
            at: uguisu_core::util::now(),
            level,
            text,
        });
    }

    /// Up to `count` lines, the newest first.
    pub fn latest(&self, count: usize) -> Vec<LogLine> {
        self.lines
            .lock()
            .unwrap()
            .iter()
            .rev()
            .take(count)
            .cloned()
            .collect()
    }
}

/// Writes the events of Uguisu into the [`Logbook`].
pub struct LogbookLayer(pub &'static Logbook);

impl<S: Subscriber> Layer<S> for LogbookLayer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let metadata = event.metadata();
        // More verbose levels compare greater.
        if *metadata.level() > Level::INFO || !is_own(metadata.target()) {
            return;
        }
        let mut text = Text::default();
        event.record(&mut text);
        self.0.push(*metadata.level(), &text.finish());
    }
}

fn is_own(target: &str) -> bool {
    target == "uguisu"
        || target.starts_with("uguisu::")
        || target == "uguisu_core"
        || target.starts_with("uguisu_core::")
}

/// The message of an event followed by its fields, as `name=value`.
#[derive(Default)]
struct Text {
    message: String,
    fields: String,
}

impl Text {
    fn finish(self) -> String {
        match (self.message.is_empty(), self.fields.is_empty()) {
            (_, true) => self.message,
            (true, false) => self.fields,
            (false, false) => format!("{} · {}", self.message, self.fields),
        }
    }

    fn field(&mut self, field: &Field, value: &dyn std::fmt::Display) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value}");
        } else {
            if !self.fields.is_empty() {
                self.fields.push(' ');
            }
            let _ = write!(self.fields, "{}={value}", field.name());
        }
    }
}

impl Visit for Text {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.field(field, &value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.field(field, &format_args!("{value:?}"));
    }
}

/// Removes user name and password from every address in `text`.
fn scrub(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("://") {
        let (before, after) = rest.split_at(start + 3);
        out.push_str(before);
        // The authority ends at the path, query or fragment, or where the address ends.
        let end = after
            .find(|c: char| {
                matches!(c, '/' | '?' | '#') || c.is_whitespace() || "\"'<>()".contains(c)
            })
            .unwrap_or(after.len());
        let authority = &after[..end];
        match authority.rfind('@') {
            Some(at) => out.push_str(&authority[at + 1..]),
            None => out.push_str(authority),
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn credentials_in_addresses_are_removed() {
        assert_eq!(
            scrub("cannot add https://ann:secret@example.org/feed.xml: refused"),
            "cannot add https://example.org/feed.xml: refused"
        );
        assert_eq!(
            scrub("from (http://u:p@host:8080) and ftp://plain.example/a"),
            "from (http://host:8080) and ftp://plain.example/a"
        );
        assert_eq!(scrub("no address here"), "no address here");
    }

    #[test]
    fn keeps_own_lines_with_their_fields_and_drops_others() {
        static BOOK: Logbook = Logbook::new();
        let subscriber = tracing_subscriber::registry().with(LogbookLayer(&BOOK));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "uguisu_core::service", episode = "Folge 1", "archived");
            tracing::warn!(target: "uguisu::web", "search failed");
            tracing::debug!(target: "uguisu_core::service", "too detailed");
            tracing::info!(target: "reqwest::connect", "connecting to https://u:p@example.org/");
            tracing::info!(target: "uguisu_other", "not ours");
        });
        let lines = BOOK.latest(10);
        let texts: Vec<&str> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, ["search failed", "archived · episode=Folge 1"]);
        assert_eq!(lines[0].level, Level::WARN);
    }

    #[test]
    fn the_book_is_bounded() {
        static BOOK: Logbook = Logbook::new();
        for number in 0..LINES + 5 {
            BOOK.push(Level::INFO, &format!("line {number}"));
        }
        BOOK.push(Level::INFO, &"x".repeat(LINE_CHARS + 50));
        let lines = BOOK.latest(usize::MAX);
        assert_eq!(lines.len(), LINES);
        assert_eq!(lines[0].text.chars().count(), LINE_CHARS + 1);
        assert_eq!(lines.last().unwrap().text, "line 6");
    }
}
