//! Shared readiness state of the local polishing model (Splash or a custom endpoint).
//!
//! Dictation never waits for polishing: while the model is loading or unavailable the raw
//! transcript is pasted instead. [`PolishStatusCell`] is the single source of truth that the
//! dictation path reads and the menu bar observes, so unpolished output is never silent.
//! [`LoadTracker`] follows a launch through `splash-server.log` to report download progress
//! and notice a load that has stalled.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// An installed model normally loads and warms up in 4–17 s.
const LOAD_STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest silence tolerated while Splash downloads or prepares weights.
const OUTPUT_STALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PolishStatus {
    /// Nothing has been observed yet (or Local Mode isn't active).
    #[default]
    Unknown,
    /// Splash is starting. `Some` describes a one-time install/download step; `None` is an
    /// ordinary load of an already installed model.
    Loading(Option<String>),
    Ready,
    /// Dictations are being pasted unpolished, with a short user-facing reason.
    Unavailable(String),
}

#[derive(Debug, Clone, Default)]
pub struct PolishSnapshot {
    pub status: PolishStatus,
    /// Incremented each time polishing newly becomes unavailable, so the UI can announce each
    /// failure exactly once.
    pub failure_episode: u64,
}

pub struct PolishStatusCell {
    tx: watch::Sender<PolishSnapshot>,
}

impl Default for PolishStatusCell {
    fn default() -> Self {
        Self {
            tx: watch::Sender::new(PolishSnapshot::default()),
        }
    }
}

impl PolishStatusCell {
    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<PolishStatusCell>> = OnceLock::new();
        Arc::clone(GLOBAL.get_or_init(Arc::default))
    }

    pub fn subscribe(&self) -> watch::Receiver<PolishSnapshot> {
        self.tx.subscribe()
    }

    pub fn status(&self) -> PolishStatus {
        self.tx.borrow().status.clone()
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.tx.borrow().status, PolishStatus::Loading(_))
    }

    fn transition(&self, next: impl FnOnce(&PolishStatus) -> Option<PolishStatus>) {
        self.tx.send_if_modified(|snap| {
            let Some(status) = next(&snap.status).filter(|s| *s != snap.status) else {
                return false;
            };
            if matches!(status, PolishStatus::Unavailable(_))
                && !matches!(snap.status, PolishStatus::Unavailable(_))
            {
                snap.failure_episode += 1;
            }
            snap.status = status;
            true
        });
    }

    /// Starts a launch the user asked for (app launch, engine switch, or manual retry).
    pub fn begin_load(&self, detail: Option<String>) {
        self.transition(|_| Some(PolishStatus::Loading(detail)));
    }

    /// Starts an automatic background recovery. An existing failure stays visible until
    /// polishing actually works again, so the menu bar doesn't flicker between attempts.
    pub fn begin_auto_load(&self) {
        self.transition(|cur| match cur {
            PolishStatus::Unavailable(_) => None,
            _ => Some(PolishStatus::Loading(None)),
        });
    }

    /// Updates the progress text without overriding a failure or a finished load.
    pub fn set_loading_detail(&self, detail: Option<String>) {
        self.transition(|cur| {
            matches!(cur, PolishStatus::Loading(_)).then_some(PolishStatus::Loading(detail))
        });
    }

    pub fn set_ready(&self) {
        self.transition(|_| Some(PolishStatus::Ready));
    }

    /// Records that a reachable server was found, unless a failure is being reported: only a
    /// polished dictation (or a fresh launch) proves that a failing server recovered.
    pub fn set_ready_unless_failed(&self) {
        self.transition(|cur| match cur {
            PolishStatus::Unavailable(_) => None,
            _ => Some(PolishStatus::Ready),
        });
    }

    pub fn set_unavailable(&self, reason: impl Into<String>) {
        let reason = reason.into();
        self.transition(|_| Some(PolishStatus::Unavailable(reason)));
    }

    pub fn reset(&self) {
        self.transition(|_| Some(PolishStatus::Unknown));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogEvent {
    Downloading(u8),
    Loading,
}

/// Recognizes the few Splash log lines Vibo cares about. Anything else is ignored, so a
/// changed log format only costs progress detail.
fn parse_log_line(line: &str) -> Option<LogEvent> {
    let line = line.trim();
    if line.starts_with("Downloading ") {
        let percent = line.strip_suffix("%)")?.rsplit_once('(')?.1;
        return percent
            .parse::<u8>()
            .ok()
            .filter(|p| *p <= 100)
            .map(LogEvent::Downloading);
    }
    let is_loading = line.contains(" is already installed in ")
        || line.contains(" Loading · ")
        || line.contains(" Warming up · ");
    is_loading.then_some(LogEvent::Loading)
}

/// Reads lines appended to a log file after a starting offset.
struct LogTail {
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
}

impl LogTail {
    fn from_end(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            offset: std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            partial: Vec::new(),
        }
    }

    fn read_new_lines(&mut self) -> Vec<String> {
        let Ok(mut file) = File::open(&self.path) else {
            return Vec::new();
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len < self.offset {
            // The log is truncated on spawn once it grows past its size cap.
            self.offset = 0;
            self.partial.clear();
        }
        if len == self.offset || file.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        let Ok(read) = file.take(len - self.offset).read_to_end(&mut buf) else {
            return Vec::new();
        };
        self.offset += read as u64;
        self.partial.extend_from_slice(&buf);

        let Some(last_newline) = self.partial.iter().rposition(|b| *b == b'\n') else {
            return Vec::new();
        };
        let rest = self.partial.split_off(last_newline + 1);
        let complete = std::mem::replace(&mut self.partial, rest);
        String::from_utf8_lossy(&complete)
            .lines()
            .map(str::to_string)
            .collect()
    }
}

/// Follows one Splash launch through its log to report downloads and detect stalls.
pub struct LoadTracker {
    tail: LogTail,
    download_percent: Option<u8>,
    loading_since: Option<Instant>,
    last_output: Instant,
}

impl LoadTracker {
    /// Must be created before Splash is spawned so earlier launches' output is ignored.
    pub fn start(log_path: &Path) -> Self {
        Self {
            tail: LogTail::from_end(log_path),
            download_percent: None,
            loading_since: None,
            last_output: Instant::now(),
        }
    }

    pub fn poll(&mut self) {
        let lines = self.tail.read_new_lines();
        self.observe(&lines, Instant::now());
    }

    fn observe(&mut self, lines: &[String], now: Instant) {
        if !lines.is_empty() {
            self.last_output = now;
        }
        for event in lines.iter().filter_map(|l| parse_log_line(l)) {
            match event {
                LogEvent::Downloading(percent) => {
                    self.download_percent = Some(percent);
                    self.loading_since = None;
                }
                LogEvent::Loading => {
                    self.download_percent = None;
                    self.loading_since.get_or_insert(now);
                }
            }
        }
    }

    /// Menu text for a one-time download, or `None` during an ordinary load.
    pub fn detail(&self) -> Option<String> {
        self.download_percent
            .map(|p| format!("Downloading polishing model… {p}%"))
    }

    pub fn stall_reason(&self) -> Option<&'static str> {
        self.stall_reason_at(Instant::now())
    }

    fn stall_reason_at(&self, now: Instant) -> Option<&'static str> {
        if let Some(since) = self.loading_since {
            return (now.saturating_duration_since(since) >= LOAD_STALL_TIMEOUT)
                .then_some("The model is taking too long to load");
        }
        (now.saturating_duration_since(self.last_output) >= OUTPUT_STALL_TIMEOUT)
            .then_some("The model download has stalled")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn lines(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn automatic_recovery_keeps_failure_visible_until_ready() {
        let cell = PolishStatusCell::default();
        cell.begin_auto_load();
        assert_eq!(cell.status(), PolishStatus::Loading(None));

        cell.set_unavailable("crashed");
        cell.begin_auto_load();
        cell.set_loading_detail(Some("50%".into()));
        cell.set_ready_unless_failed();
        assert_eq!(cell.status(), PolishStatus::Unavailable("crashed".into()));

        cell.set_ready();
        assert_eq!(cell.status(), PolishStatus::Ready);
    }

    #[test]
    fn each_failure_is_announced_once_until_recovery_or_manual_retry() {
        let cell = PolishStatusCell::default();
        let episode = || cell.subscribe().borrow().failure_episode;

        cell.set_unavailable("a");
        cell.set_unavailable("b");
        cell.begin_auto_load();
        cell.set_unavailable("c");
        assert_eq!(episode(), 1);

        cell.begin_load(None);
        assert_eq!(cell.status(), PolishStatus::Loading(None));
        cell.set_unavailable("d");
        assert_eq!(episode(), 2);

        cell.set_ready();
        cell.set_unavailable("e");
        assert_eq!(episode(), 3);
    }

    #[test]
    fn unchanged_status_does_not_wake_observers() {
        let cell = PolishStatusCell::default();
        cell.set_ready();
        let mut rx = cell.subscribe();
        rx.mark_unchanged();
        cell.set_ready();
        assert!(!rx.has_changed().unwrap());
        cell.reset();
        assert!(rx.has_changed().unwrap());
    }

    #[test]
    fn parses_splash_log_lines() {
        assert_eq!(
            parse_log_line("Downloading unsloth/Qwen3.6-35B-A3B-GGUF: 4.41 of 35.18 GB (12%)"),
            Some(LogEvent::Downloading(12))
        );
        assert_eq!(
            parse_log_line("09:58:09 Loading · unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M"),
            Some(LogEvent::Loading)
        );
        assert_eq!(
            parse_log_line("09:58:14 Warming up · 0 of 14 steps"),
            Some(LogEvent::Loading)
        );
        assert_eq!(
            parse_log_line("Splash model a/b:c is already installed in /Users/me/models/x"),
            Some(LogEvent::Loading)
        );
        for ignored in [
            "",
            "Downloading something new",
            "Downloading x: 1 of 2 GB (999%)",
            "Fetching 2 file(s), 35.18 GB, from unsloth/x@abc; cached files are reused.",
            "09:56:27 Stopping · releasing engine resources",
        ] {
            assert_eq!(parse_log_line(ignored), None, "{ignored}");
        }
    }

    #[test]
    fn tail_skips_earlier_launches_and_joins_partial_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("splash.log");
        std::fs::write(&path, "old launch\n").unwrap();
        let mut tail = LogTail::from_end(&path);
        assert!(tail.read_new_lines().is_empty());

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"first\nsec").unwrap();
        assert_eq!(tail.read_new_lines(), lines(&["first"]));
        file.write_all(b"ond\n").unwrap();
        assert_eq!(tail.read_new_lines(), lines(&["second"]));

        std::fs::write(&path, "new\n").unwrap();
        assert_eq!(tail.read_new_lines(), lines(&["new"]));
    }

    #[test]
    fn detects_stalled_loads_and_silent_downloads() {
        let mut tracker = LoadTracker::start(Path::new("/nonexistent/splash.log"));
        let t0 = tracker.last_output;
        let at = |secs| t0 + Duration::from_secs(secs);

        // A slow download that keeps reporting progress never counts as stalled.
        tracker.observe(&lines(&["Downloading m: 1 of 9 GB (10%)"]), at(500));
        assert_eq!(
            tracker.detail().as_deref(),
            Some("Downloading polishing model… 10%")
        );
        assert!(tracker.stall_reason_at(at(1_000)).is_none());
        assert!(tracker.stall_reason_at(at(1_100)).is_some());

        // Loading is timed from its first line; later warmup output doesn't extend it.
        tracker.observe(&lines(&["09:00:00 Loading · m"]), at(1_200));
        tracker.observe(&lines(&["09:00:30 Warming up · 1 of 14 steps"]), at(1_230));
        assert!(tracker.detail().is_none());
        assert!(tracker.stall_reason_at(at(1_259)).is_none());
        assert!(tracker.stall_reason_at(at(1_260)).is_some());
    }
}
