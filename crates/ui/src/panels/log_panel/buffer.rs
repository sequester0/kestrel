//! Pure, GPUI-independent log buffer behind [`super::LogPanel`].
//!
//! The buffer keeps a bounded ring of incoming lines, the sequence numbers that match the
//! current text filter and level mask, and an optional pause snapshot. It never touches GPUI, so
//! eviction, filtering, pause and export rules stay unit-testable without a window.
//!
//! Sequence numbers are the panel's stable row identity: they only ever grow, so a row that is
//! selected or scrolled to keeps pointing at the same line until it is evicted.

use std::collections::VecDeque;

use kestrel_core::LogLine;
use kestrel_core::log_level;

/// Number of lines a [`LogBuffer`] retains before dropping the oldest ones.
pub const DEFAULT_CAPACITY: usize = 50_000;

/// One buffered log line, classified once when it arrives.
#[derive(Debug, Clone)]
pub struct LogEntry {
    /// Monotonic sequence number, unique for the lifetime of the buffer.
    pub seq: u64,
    /// Server-provided timestamp, as an opaque string.
    pub timestamp: Option<String>,
    /// Source of the line (pod, container, build step, ...).
    pub source: Option<String>,
    /// Log text, without the trailing newline.
    pub message: String,
    /// `message` lowercased once, so a case-insensitive filter never re-folds the text.
    pub lower: Box<str>,
    /// Level detected when the line arrived.
    pub level: log_level::LogLevel,
    /// Whether the line arrived on stderr.
    pub stderr: bool,
}

/// Which severities the level chips let through.
///
/// `Error` covers errors and fatals and `Debug` covers debug and trace output, matching the four
/// chips of the panel. Lines without a recognizable level are not a fifth filter: they stay
/// visible for as long as at least one chip is enabled and disappear only when every chip is
/// off, so a plain `GET /health` line is never silently hidden by level filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelMask {
    /// Errors and fatals.
    pub error: bool,
    /// Warnings.
    pub warn: bool,
    /// Informational lines.
    pub info: bool,
    /// Debug and trace lines.
    pub debug: bool,
}

impl Default for LevelMask {
    fn default() -> Self {
        Self::all()
    }
}

impl LevelMask {
    /// Every level is shown.
    pub const fn all() -> Self {
        Self {
            error: true,
            warn: true,
            info: true,
            debug: true,
        }
    }

    /// No level is shown, which also hides lines without a level.
    pub const fn none() -> Self {
        Self {
            error: false,
            warn: false,
            info: false,
            debug: false,
        }
    }

    /// Whether at least one level is enabled.
    pub const fn any(self) -> bool {
        self.error || self.warn || self.info || self.debug
    }

    /// Whether `level` passes this mask.
    pub fn includes(self, level: log_level::LogLevel) -> bool {
        match level {
            log_level::LogLevel::Error | log_level::LogLevel::Fatal => self.error,
            log_level::LogLevel::Warn => self.warn,
            log_level::LogLevel::Info => self.info,
            log_level::LogLevel::Debug | log_level::LogLevel::Trace => self.debug,
            log_level::LogLevel::Unknown => self.any(),
        }
    }
}

/// Formats one entry the way the panel copies and exports it.
///
/// The timestamp and source are bracketed prefixes in `kubectl logs --timestamps` style; the
/// message itself is never rewritten.
pub fn format_entry(entry: &LogEntry) -> String {
    let mut line = String::with_capacity(entry.message.len() + 32);
    if let Some(timestamp) = &entry.timestamp {
        line.push('[');
        line.push_str(timestamp);
        line.push_str("] ");
    }
    if let Some(source) = &entry.source {
        line.push('[');
        line.push_str(source);
        line.push_str("] ");
    }
    line.push_str(&entry.message);
    line
}

/// The bounded, filtered window over a log stream.
#[derive(Debug)]
pub struct LogBuffer {
    /// Retained lines in arrival order.
    entries: VecDeque<LogEntry>,
    /// Sequence number the next arriving line receives.
    next_seq: u64,
    /// Sequence numbers of the retained lines that match [`filter`](Self::filter) and
    /// [`level_mask`](Self::level_mask), in ascending order.
    filtered: VecDeque<u64>,
    /// How many leading [`filtered`](Self::filtered) entries the pause snapshot exposes.
    visible_count: usize,
    /// Current text filter; empty matches everything.
    filter: String,
    /// [`filter`](Self::filter) lowercased once for the case-insensitive pass.
    filter_lower: String,
    /// Whether the text filter matches case-sensitively.
    case_sensitive: bool,
    /// Which levels pass.
    level_mask: LevelMask,
    /// Exclusive sequence boundary of the pause snapshot; `None` while live.
    paused_at: Option<u64>,
    /// Maximum number of retained lines.
    capacity: usize,
}

impl Default for LogBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl LogBuffer {
    /// Creates a buffer with [`DEFAULT_CAPACITY`] and no filter.
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }

    /// Creates a buffer that retains at most `capacity` lines.
    ///
    /// A zero capacity is raised to one, so a line is never dropped before it can be rendered.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            next_seq: 0,
            filtered: VecDeque::new(),
            visible_count: 0,
            filter: String::new(),
            filter_lower: String::new(),
            case_sensitive: false,
            level_mask: LevelMask::all(),
            paused_at: None,
            capacity: capacity.max(1),
        }
    }

    /// Maximum number of retained lines.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of retained lines, filtered or not.
    pub fn total_len(&self) -> usize {
        self.entries.len()
    }

    /// Number of retained lines that match the filter and level mask.
    pub fn filtered_len(&self) -> usize {
        self.filtered.len()
    }

    /// Number of rows currently visible, respecting the pause snapshot.
    pub fn visible_len(&self) -> usize {
        self.visible_count
    }

    /// Whether the view is frozen at the snapshot taken by [`pause`](Self::pause).
    pub fn is_paused(&self) -> bool {
        self.paused_at.is_some()
    }

    /// The current text filter.
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Whether the text filter matches case-sensitively.
    pub fn case_sensitive(&self) -> bool {
        self.case_sensitive
    }

    /// The active level mask.
    pub fn level_mask(&self) -> LevelMask {
        self.level_mask
    }

    /// Sequence number the next pushed line will receive.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Appends `lines`, classifying each one and evicting the oldest entries past capacity.
    ///
    /// The filtered index is updated in the same pass, so eviction can never leave a filtered
    /// sequence number without its entry.
    pub fn push_batch(&mut self, lines: impl IntoIterator<Item = LogLine>) {
        for line in lines {
            let level = log_level::detect(&line.message);
            let entry = LogEntry {
                seq: self.next_seq,
                timestamp: line.timestamp,
                source: line.source,
                lower: line.message.to_lowercase().into_boxed_str(),
                message: line.message,
                level,
                stderr: line.is_stderr,
            };
            self.next_seq = self.next_seq.saturating_add(1);

            if self.matches(&entry) {
                self.filtered.push_back(entry.seq);
                if self.paused_at.is_none() {
                    self.visible_count += 1;
                }
            }
            self.entries.push_back(entry);

            while self.entries.len() > self.capacity {
                let Some(evicted) = self.entries.pop_front() else {
                    break;
                };
                if self.filtered.front() == Some(&evicted.seq) {
                    self.filtered.pop_front();
                    self.visible_count = self.visible_count.saturating_sub(1);
                }
            }
        }
    }

    /// Replaces the text filter and rescans the retained lines once.
    pub fn set_filter(&mut self, filter: String, case_sensitive: bool) {
        self.filter_lower = filter.to_lowercase();
        self.filter = filter;
        self.case_sensitive = case_sensitive;
        self.rebuild_filtered();
    }

    /// Replaces the level mask and rescans the retained lines once.
    pub fn set_level_mask(&mut self, mask: LevelMask) {
        if self.level_mask == mask {
            return;
        }
        self.level_mask = mask;
        self.rebuild_filtered();
    }

    /// Freezes the view at the lines that are present right now.
    ///
    /// Lines pushed later still enter the buffer and the filtered index, but stay hidden until
    /// [`resume`](Self::resume). Pausing an already paused buffer is a no-op.
    pub fn pause(&mut self) {
        if self.paused_at.is_some() {
            return;
        }
        let cutoff = self.next_seq;
        self.paused_at = Some(cutoff);
        self.visible_count = self
            .filtered
            .iter()
            .take_while(|seq| **seq < cutoff)
            .count();
    }

    /// Drops the pause snapshot and shows every matching line again.
    pub fn resume(&mut self) {
        if self.paused_at.take().is_some() {
            self.visible_count = self.filtered.len();
        }
    }

    /// Number of matching lines that arrived after the pause snapshot.
    pub fn paused_new_count(&self) -> usize {
        self.filtered.len() - self.visible_count
    }

    /// The `index`-th visible line, respecting the pause snapshot.
    pub fn visible(&self, index: usize) -> Option<&LogEntry> {
        if index >= self.visible_count {
            return None;
        }
        let seq = *self.filtered.get(index)?;
        self.entry(seq)
    }

    /// The retained line with sequence number `seq`, filtered or not.
    pub fn entry(&self, seq: u64) -> Option<&LogEntry> {
        let first = self.entries.front()?.seq;
        let offset = usize::try_from(seq.checked_sub(first)?).ok()?;
        self.entries.get(offset)
    }

    /// Drops every retained line but keeps sequence numbers monotonic.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.filtered.clear();
        self.visible_count = 0;
    }

    /// Formats every currently visible line for Copy and Export.
    pub fn export_text(&self) -> String {
        let mut text = String::new();
        for index in 0..self.visible_count {
            let Some(entry) = self.visible(index) else {
                continue;
            };
            text.push_str(&format_entry(entry));
            text.push('\n');
        }
        text
    }

    /// Rebuilds the filtered index and the visible prefix in one pass.
    fn rebuild_filtered(&mut self) {
        let mut filtered = VecDeque::with_capacity(self.filtered.capacity());
        let mut visible = 0;
        for entry in &self.entries {
            if !self.matches(entry) {
                continue;
            }
            filtered.push_back(entry.seq);
            if self.paused_at.is_none_or(|cutoff| entry.seq < cutoff) {
                visible += 1;
            }
        }
        self.filtered = filtered;
        self.visible_count = visible;
    }

    /// Whether `entry` passes both the level mask and the text filter.
    fn matches(&self, entry: &LogEntry) -> bool {
        if !self.level_mask.includes(entry.level) {
            return false;
        }
        if self.filter.is_empty() {
            return true;
        }
        if self.case_sensitive {
            entry.message.contains(&self.filter)
        } else {
            entry.lower.contains(&self.filter_lower)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(message: &str) -> LogLine {
        LogLine::new(message)
    }

    fn decorated(message: &str, timestamp: &str, source: &str) -> LogLine {
        LogLine {
            timestamp: Some(timestamp.to_string()),
            source: Some(source.to_string()),
            message: message.to_string(),
            is_stderr: false,
        }
    }

    fn messages(buffer: &LogBuffer) -> Vec<String> {
        (0..buffer.visible_len())
            .filter_map(|index| buffer.visible(index).map(|entry| entry.message.clone()))
            .collect()
    }

    #[test]
    fn pushes_lines_in_order_and_exposes_them() {
        let mut buffer = LogBuffer::with_capacity(4);
        buffer.push_batch([line("first"), line("second")]);

        assert_eq!(buffer.total_len(), 2);
        assert_eq!(buffer.filtered_len(), 2);
        assert_eq!(buffer.visible_len(), 2);
        assert_eq!(
            buffer.visible(0).map(|entry| entry.message.as_str()),
            Some("first")
        );
        assert_eq!(
            buffer.visible(1).map(|entry| entry.message.as_str()),
            Some("second")
        );
        assert!(buffer.visible(2).is_none());
        assert_eq!(buffer.next_seq(), 2);
    }

    #[test]
    fn evicts_the_oldest_lines_at_capacity() {
        let mut buffer = LogBuffer::with_capacity(3);
        buffer.push_batch((0..5).map(|index| line(&format!("line {index}"))));

        assert_eq!(buffer.total_len(), 3);
        assert_eq!(messages(&buffer), vec!["line 2", "line 3", "line 4"]);
        assert_eq!(buffer.visible(0).map(|entry| entry.seq), Some(2));
    }

    #[test]
    fn evicted_lines_leave_the_filtered_index() {
        let mut buffer = LogBuffer::with_capacity(3);
        buffer.set_filter("keep".to_string(), true);
        buffer.push_batch([
            line("keep 0"),
            line("drop 0"),
            line("keep 1"),
            line("keep 2"),
        ]);

        assert_eq!(buffer.total_len(), 3);
        assert_eq!(buffer.filtered_len(), 2);
        assert_eq!(messages(&buffer), vec!["keep 1", "keep 2"]);
    }

    #[test]
    fn sequence_numbers_stay_monotonic_after_clear() {
        let mut buffer = LogBuffer::new();
        buffer.push_batch([line("a"), line("b")]);
        buffer.clear();

        assert_eq!(buffer.total_len(), 0);
        assert_eq!(buffer.next_seq(), 2);

        buffer.push_batch([line("c")]);
        assert_eq!(buffer.visible(0).map(|entry| entry.seq), Some(2));
        assert_eq!(buffer.total_len(), 1);
    }

    #[test]
    fn filters_case_insensitively_and_sensitively() {
        let mut buffer = LogBuffer::new();
        buffer.push_batch([line("GET /health"), line("get /users"), line("POST /login")]);

        buffer.set_filter("get".to_string(), false);
        assert_eq!(messages(&buffer), vec!["GET /health", "get /users"]);

        buffer.set_filter("get".to_string(), true);
        assert_eq!(messages(&buffer), vec!["get /users"]);

        buffer.set_filter(String::new(), true);
        assert_eq!(buffer.visible_len(), 3);
    }

    #[test]
    fn filters_unicode_text_case_insensitively() {
        let mut buffer = LogBuffer::new();
        buffer.push_batch([line("AYŞE logged in"), line("other")]);

        buffer.set_filter("ayşe".to_string(), false);
        assert_eq!(messages(&buffer), vec!["AYŞE logged in"]);
    }

    #[test]
    fn level_mask_covers_error_fatal_and_debug_trace() {
        let mut buffer = LogBuffer::new();
        buffer.push_batch([
            line("ERROR boom"),
            line("FATAL dead"),
            line("WARN slow"),
            line("INFO ready"),
            line("DEBUG detail"),
            line("TRACE enter"),
        ]);
        assert_eq!(buffer.visible_len(), 6);

        buffer.set_level_mask(LevelMask::none());
        assert_eq!(buffer.visible_len(), 0);

        let mut only_error = LevelMask::none();
        only_error.error = true;
        buffer.set_level_mask(only_error);
        assert_eq!(messages(&buffer), vec!["ERROR boom", "FATAL dead"]);

        let mut only_warn = LevelMask::none();
        only_warn.warn = true;
        buffer.set_level_mask(only_warn);
        assert_eq!(messages(&buffer), vec!["WARN slow"]);

        let mut only_info = LevelMask::none();
        only_info.info = true;
        buffer.set_level_mask(only_info);
        assert_eq!(messages(&buffer), vec!["INFO ready"]);

        let mut only_debug = LevelMask::none();
        only_debug.debug = true;
        buffer.set_level_mask(only_debug);
        assert_eq!(messages(&buffer), vec!["DEBUG detail", "TRACE enter"]);
    }

    #[test]
    fn plain_lines_follow_the_mask_as_a_whole() {
        let mut buffer = LogBuffer::new();
        buffer.push_batch([line("INFO ready"), line("plain server line")]);
        assert_eq!(buffer.visible_len(), 2);

        buffer.set_level_mask(LevelMask::none());
        assert_eq!(
            buffer.visible_len(),
            0,
            "disabling every chip hides plain lines too"
        );

        let mut only_info = LevelMask::none();
        only_info.info = true;
        buffer.set_level_mask(only_info);
        assert_eq!(messages(&buffer), vec!["INFO ready", "plain server line"]);
    }

    #[test]
    fn pause_freezes_the_visible_snapshot() {
        let mut buffer = LogBuffer::new();
        buffer.push_batch([line("one"), line("two"), line("three")]);
        buffer.pause();

        assert!(buffer.is_paused());
        assert_eq!(buffer.visible_len(), 3);
        assert_eq!(buffer.paused_new_count(), 0);

        buffer.push_batch([line("four"), line("five")]);
        assert_eq!(buffer.total_len(), 5);
        assert_eq!(buffer.filtered_len(), 5);
        assert_eq!(buffer.visible_len(), 3);
        assert_eq!(buffer.paused_new_count(), 2);
        assert_eq!(messages(&buffer), vec!["one", "two", "three"]);

        buffer.resume();
        assert!(!buffer.is_paused());
        assert_eq!(buffer.visible_len(), 5);
        assert_eq!(buffer.paused_new_count(), 0);
    }

    #[test]
    fn pause_counts_only_matching_new_lines() {
        let mut buffer = LogBuffer::new();
        buffer.push_batch([line("alpha")]);
        buffer.set_filter("alpha".to_string(), true);
        buffer.pause();

        buffer.push_batch([line("alpha again"), line("beta")]);

        assert_eq!(buffer.filtered_len(), 2, "beta is filtered out");
        assert_eq!(buffer.paused_new_count(), 1);
        assert_eq!(buffer.visible_len(), 1);
    }

    #[test]
    fn eviction_while_paused_keeps_the_snapshot_consistent() {
        let mut buffer = LogBuffer::with_capacity(2);
        buffer.push_batch([line("old 1"), line("old 2")]);
        buffer.pause();
        buffer.push_batch([line("new 1"), line("new 2")]);

        assert_eq!(buffer.total_len(), 2);
        assert_eq!(buffer.visible_len(), 0, "the paused snapshot was evicted");
        assert_eq!(buffer.paused_new_count(), 2);

        buffer.resume();
        assert_eq!(messages(&buffer), vec!["new 1", "new 2"]);
    }

    #[test]
    fn clear_resets_lines_and_keeps_the_counter() {
        let mut buffer = LogBuffer::new();
        buffer.push_batch([line("a"), line("b")]);
        buffer.set_filter("a".to_string(), true);
        buffer.clear();

        assert_eq!(buffer.total_len(), 0);
        assert_eq!(buffer.filtered_len(), 0);
        assert_eq!(buffer.visible_len(), 0);
        assert_eq!(buffer.export_text(), "");

        buffer.push_batch([line("ca")]);
        assert_eq!(buffer.visible(0).map(|entry| entry.seq), Some(2));
        assert_eq!(buffer.filtered_len(), 1);
    }

    #[test]
    fn export_text_formats_visible_lines() {
        let mut buffer = LogBuffer::new();
        buffer.push_batch([
            decorated("started", "2026-12-14T10:00:00Z", "api-0"),
            line("plain line"),
            LogLine {
                timestamp: None,
                source: None,
                message: "boom".to_string(),
                is_stderr: true,
            },
        ]);

        assert_eq!(
            buffer.export_text(),
            "[2026-12-14T10:00:00Z] [api-0] started\nplain line\nboom\n"
        );

        buffer.set_filter("boom".to_string(), true);
        assert_eq!(buffer.export_text(), "boom\n");

        buffer.resume();
        buffer.pause();
        buffer.push_batch([line("late")]);
        assert_eq!(
            buffer.export_text(),
            "boom\n",
            "the paused snapshot is what gets exported"
        );
    }

    #[test]
    fn entries_keep_their_source_and_stderr_flags() {
        let mut buffer = LogBuffer::new();
        buffer.push_batch([LogLine {
            timestamp: Some("t".to_string()),
            source: Some("api-0".to_string()),
            message: "WARN pressure".to_string(),
            is_stderr: true,
        }]);

        let entry = buffer.visible(0).expect("the line is visible");
        assert_eq!(entry.source.as_deref(), Some("api-0"));
        assert!(entry.stderr);
        assert_eq!(entry.level, log_level::LogLevel::Warn);
        assert_eq!(entry.lower.as_ref(), "warn pressure");
    }
}
