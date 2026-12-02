//! Lineage events and Lessons written by the live-swap machinery (RFC 0006, RFC 0002).
//!
//! Writing a Lesson or an event never fails the program (RFC 0002): sinks swallow
//! their own errors.

use std::{
    fs::OpenOptions,
    io::Write,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

use crate::live::{config::Origin, record::sha256_hex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// A process published a snapshot with this variant live.
    Swapped,
    /// A process refused a swap; `reason` names the failed check.
    SwapRefused,
    /// A process unloaded a variant's code.
    Drained,
    /// A process went back to an earlier variant (RFC 0006, "Probation").
    Reverted,
    /// A variant was marked extinct for this process after an automatic revert.
    Extinct,
}

/// A lineage event, with RFC 0006's `{gene, variant, process, origin, epoch, actor}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineageEvent {
    pub kind: EventKind,
    pub gene: String,
    pub variant: String,
    pub process: String,
    pub origin: Origin,
    pub epoch: u64,
    pub actor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub time: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LessonSite {
    pub module: String,
    pub function: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gene: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Redaction {
    pub policy: String,
    pub fields_redacted: Vec<String>,
}

/// A Lesson that conforms to `spec/lesson.schema.json` (`evo.lesson/v0`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Lesson {
    pub schema: &'static str,
    pub id: String,
    pub time: String,
    pub project: String,
    pub origin: Origin,
    pub kind: String,
    pub message: String,
    pub site: LessonSite,
    pub recorded: bool,
    pub severity: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub redaction: Redaction,
}

impl Lesson {
    pub(crate) fn new(
        project: &str,
        origin: Origin,
        kind: &str,
        severity: &'static str,
        message: String,
        site: LessonSite,
    ) -> Self {
        Lesson {
            schema: "evo.lesson/v0",
            id: ulid(),
            time: now_rfc3339(),
            project: project.to_string(),
            origin,
            kind: kind.to_string(),
            message: truncate(message, 4096),
            site,
            recorded: true,
            severity,
            tags: vec!["live".to_string()],
            redaction: Redaction {
                policy: "default".to_string(),
                fields_redacted: Vec::new(),
            },
        }
    }
}

/// Where lineage events go: the process's **local** fossil store.
pub trait EventSink: Send + Sync {
    fn event(&self, event: LineageEvent);
}

/// Where Lessons go. Must not fail the program.
pub trait LessonSink: Send + Sync {
    fn lesson(&self, lesson: Lesson);
}

/// Keeps events and Lessons in memory. For tests and the REPL.
#[derive(Default)]
pub struct MemoryLog {
    events: Mutex<Vec<LineageEvent>>,
    lessons: Mutex<Vec<Lesson>>,
}

impl MemoryLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn events(&self) -> Vec<LineageEvent> {
        self.events.lock().map(|e| e.clone()).unwrap_or_default()
    }

    pub fn lessons(&self) -> Vec<Lesson> {
        self.lessons.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

impl EventSink for MemoryLog {
    fn event(&self, event: LineageEvent) {
        if let Ok(mut events) = self.events.lock() {
            events.push(event);
        }
    }
}

impl LessonSink for MemoryLog {
    fn lesson(&self, lesson: Lesson) {
        if let Ok(mut lessons) = self.lessons.lock() {
            lessons.push(lesson);
        }
    }
}

/// Appends events and Lessons as JSON lines, one file each. Write errors are ignored:
/// a full disk must not stop the program (RFC 0002).
pub struct JsonlLog {
    events: PathBuf,
    lessons: PathBuf,
    lock: Mutex<()>,
}

impl JsonlLog {
    pub fn new(events: impl Into<PathBuf>, lessons: impl Into<PathBuf>) -> Self {
        JsonlLog {
            events: events.into(),
            lessons: lessons.into(),
            lock: Mutex::new(()),
        }
    }

    fn append(&self, path: &PathBuf, line: Result<String, serde_json::Error>) {
        let Ok(line) = line else { return };
        let _guard = self.lock.lock();
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{line}");
        }
    }
}

impl EventSink for JsonlLog {
    fn event(&self, event: LineageEvent) {
        self.append(&self.events, serde_json::to_string(&event));
    }
}

impl LessonSink for JsonlLog {
    fn lesson(&self, lesson: Lesson) {
        self.append(&self.lessons, serde_json::to_string(&lesson));
    }
}

fn truncate(mut text: String, max: usize) -> String {
    if text.chars().count() > max {
        text = text.chars().take(max).collect();
    }
    text
}

/// A ULID: 48-bit milliseconds since the epoch, then 80 bits that are unique within
/// the process (a hash of time, process id, and a counter), in Crockford base32.
pub(crate) fn ulid() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let millis = (now.as_millis() as u64) & ((1 << 48) - 1);
    let seed = format!(
        "{}:{}:{}",
        now.as_nanos(),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let hash = sha256_hex(seed.as_bytes());
    let random = u128::from_str_radix(&hash[..20], 16).unwrap_or(0); // 80 bits
    let value: u128 = (u128::from(millis) << 80) | random;
    (0..26)
        .rev()
        .map(|i| ALPHABET[((value >> (i * 5)) & 31) as usize] as char)
        .collect()
}

/// The current time as RFC 3339 UTC, e.g. `2026-12-02T00:45:27Z`.
pub(crate) fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (y, m, d) = civil_from_days(days as i64);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_789), (2026, 12, 2));
    }

    #[test]
    fn ulids_are_well_formed_and_distinct() {
        let a = ulid();
        let b = ulid();
        assert_eq!(a.len(), 26);
        assert_ne!(a, b);
        assert!(
            a.chars()
                .all(|c| "0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(c))
        );
    }
}
