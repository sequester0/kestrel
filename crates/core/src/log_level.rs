//! Fast log-level detection.
//!
//! The log panel classifies every incoming line so it can highlight warnings and errors. This
//! module only inspects the first [`SCAN_LIMIT`] bytes of a line and never allocates, which keeps
//! it cheap enough to run for every line on the UI thread. It is a heuristic, not a parser: false
//! positives on prose that happens to contain a level word are accepted.

use serde::{Deserialize, Serialize};

/// Log severity assigned to a line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LogLevel {
    /// Trace/diagnostic output.
    Trace,
    /// Debug output.
    Debug,
    /// Informational output.
    Info,
    /// Recoverable problem.
    Warn,
    /// Failed operation.
    Error,
    /// Process/thread fatal error.
    Fatal,
    /// No level marker was found.
    #[default]
    Unknown,
}

/// Number of leading bytes inspected by [`detect`].
///
/// Structured log formats put the level near the front of the line; scanning the tail of a huge
/// payload (stack traces, SQL statements) would only add cost.
const SCAN_LIMIT: usize = 96;

/// Longest recognized level word (`information`).
const MAX_WORD: usize = 16;

/// Keys whose value carries the level in logfmt and JSON lines.
const LEVEL_KEYS: [&[u8]; 3] = [b"level", b"lvl", b"severity"];

/// Detects the level of `line`.
///
/// Recognized formats:
/// - klog style prefixes (`E1214`, `W1214`, `I1214`, `F1214`)
/// - JSON / logfmt fields (`"level":"error"`, `level=warn`, `severity: "info"`)
/// - bare tokens (`[ERROR]`, `WARN`, `DEBUG`, ...)
pub fn detect(line: &str) -> LogLevel {
    detect_bytes(scan_window(line).as_bytes())
}

/// Returns the leading UTF-8 safe prefix of `line` inspected by [`detect`].
fn scan_window(line: &str) -> &str {
    let mut end = line.len().min(SCAN_LIMIT);
    while end < line.len() && !line.is_char_boundary(end) {
        end -= 1;
    }
    &line[..end]
}

fn detect_bytes(head: &[u8]) -> LogLevel {
    if let Some(level) = klog_level(head) {
        return level;
    }
    if let Some(level) = structured_level(head) {
        return level;
    }
    bare_level(head)
}

/// Reads the severity indicated by a klog prefix (`E1214 10:00:00 ...`).
fn klog_level(head: &[u8]) -> Option<LogLevel> {
    if !head.get(1).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    match head.first()?.to_ascii_uppercase() {
        b'E' => Some(LogLevel::Error),
        b'W' => Some(LogLevel::Warn),
        b'I' => Some(LogLevel::Info),
        b'F' => Some(LogLevel::Fatal),
        _ => None,
    }
}

/// Reads a level from `key=value` (logfmt) or `"key":"value"` (JSON) fields.
fn structured_level(head: &[u8]) -> Option<LogLevel> {
    let mut index = 0;
    while index < head.len() {
        let Some(key) = LEVEL_KEYS
            .iter()
            .find(|key| starts_with_ignore_ascii_case(&head[index..], key))
        else {
            index += 1;
            continue;
        };
        // Keys must be whole words: `mylevel=error` is not a `level` field.
        if index > 0 && is_word_byte(head[index - 1]) {
            index += 1;
            continue;
        }
        let after_key = index + key.len();
        // Avoid matching `level` inside a longer word such as `levels`.
        if head.get(after_key).is_some_and(|byte| is_word_byte(*byte)) {
            index += 1;
            continue;
        }
        if let Some(level) = value_after_separator(&head[after_key..]) {
            return Some(level);
        }
        index += 1;
    }
    None
}

/// Parses the value that follows `=`, `:` or `": "` after an already matched key.
fn value_after_separator(rest: &[u8]) -> Option<LogLevel> {
    let mut index = skip_padding(rest);
    if !matches!(rest.get(index), Some(b'=') | Some(b':')) {
        return None;
    }
    index += 1;
    index += skip_padding(&rest[index..]);
    // A separator padded with more than a few quotes/whitespace is not a field we understand.
    if index > 8 {
        return None;
    }
    level_word(&rest[index..])
}

/// Skips whitespace and quotes around a field separator.
fn skip_padding(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .take_while(|byte| matches!(**byte, b' ' | b'\t' | b'"' | b'\''))
        .count()
}

/// Returns the first level word found anywhere in the line.
fn bare_level(head: &[u8]) -> LogLevel {
    let mut index = 0;
    while index < head.len() {
        if is_word_byte(head[index]) {
            let start = index;
            while index < head.len() && is_word_byte(head[index]) {
                index += 1;
            }
            if let Some(level) = level_word(&head[start..index]) {
                return level;
            }
        } else {
            index += 1;
        }
    }
    LogLevel::Unknown
}

/// Maps an ASCII word to a level, case-insensitively.
fn level_word(bytes: &[u8]) -> Option<LogLevel> {
    let len = bytes.iter().take_while(|byte| is_word_byte(**byte)).count();
    if len == 0 || len > MAX_WORD {
        return None;
    }

    let mut word = [0u8; MAX_WORD];
    for (slot, byte) in word.iter_mut().zip(&bytes[..len]) {
        *slot = byte.to_ascii_lowercase();
    }

    match &word[..len] {
        b"fatal" | b"panic" | b"crit" | b"critical" => Some(LogLevel::Fatal),
        b"error" | b"err" => Some(LogLevel::Error),
        b"warn" | b"warning" => Some(LogLevel::Warn),
        b"info" | b"information" | b"notice" => Some(LogLevel::Info),
        b"debug" => Some(LogLevel::Debug),
        b"trace" => Some(LogLevel::Trace),
        _ => None,
    }
}

/// Whether `byte` can appear inside a level word or field key.
fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// ASCII case-insensitive prefix check.
fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .get(..needle.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_klog_prefixes() {
        assert_eq!(
            detect("E1214 10:00:00.000000 1234 main.go:42] failed"),
            LogLevel::Error
        );
        assert_eq!(
            detect("W1214 10:00:00.000000 1234 main.go:42] slow"),
            LogLevel::Warn
        );
        assert_eq!(
            detect("I1214 10:00:00.000000 1234 main.go:42] started"),
            LogLevel::Info
        );
        assert_eq!(
            detect("F1214 10:00:00.000000 1234 main.go:42] dying"),
            LogLevel::Fatal
        );
        assert_eq!(detect("E1"), LogLevel::Error);
    }

    #[test]
    fn does_not_mistake_ordinary_words_for_klog_prefixes() {
        assert_eq!(detect("Everything is fine"), LogLevel::Unknown);
        assert_eq!(detect("Error123"), LogLevel::Unknown);
        assert_eq!(detect("W 1214"), LogLevel::Unknown);
    }

    #[test]
    fn detects_json_level_and_severity() {
        assert_eq!(
            detect(r#"{"time":"2026-12-14T10:00:00Z","level":"error","msg":"boom"}"#),
            LogLevel::Error
        );
        assert_eq!(
            detect(r#"{"severity": "warning", "message": "slow"}"#),
            LogLevel::Warn
        );
        assert_eq!(
            detect(r#"{"level":"debug","msg":"trace this"}"#),
            LogLevel::Debug
        );
        assert_eq!(detect(r#"{"lvl":"fatal","msg":"dying"}"#), LogLevel::Fatal);
        assert_eq!(
            detect(r#"{"LEVEL":"INFO","message":"started"}"#),
            LogLevel::Info
        );
    }

    #[test]
    fn detects_logfmt_fields() {
        assert_eq!(
            detect("time=2026-12-14T10:00:00Z level=error msg=boom"),
            LogLevel::Error
        );
        assert_eq!(
            detect("time=2026-12-14T10:00:00Z lvl=warn msg=slow"),
            LogLevel::Warn
        );
        assert_eq!(detect("severity=info msg=started"), LogLevel::Info);
        assert_eq!(detect("level=err msg=oops"), LogLevel::Error);
    }

    #[test]
    fn detects_bare_uppercase_tokens() {
        assert_eq!(detect("[ERROR] failed to connect"), LogLevel::Error);
        assert_eq!(detect("WARN  slow response"), LogLevel::Warn);
        assert_eq!(detect("INFO started"), LogLevel::Info);
        assert_eq!(detect("DEBUG request payload"), LogLevel::Debug);
        assert_eq!(detect("TRACE entering"), LogLevel::Trace);
        assert_eq!(detect("FATAL out of memory"), LogLevel::Fatal);
        assert_eq!(detect("PANIC runtime error"), LogLevel::Fatal);
        assert_eq!(detect("CRIT disk full"), LogLevel::Fatal);
        assert_eq!(detect("ERR connection refused"), LogLevel::Error);
        assert_eq!(detect("WARNING deprecated"), LogLevel::Warn);
    }

    #[test]
    fn detection_is_case_insensitive() {
        assert_eq!(detect("[error] lowercase"), LogLevel::Error);
        assert_eq!(detect("[wArNiNg] mixed"), LogLevel::Warn);
        assert_eq!(detect("debug: lowercase"), LogLevel::Debug);
        assert_eq!(detect("Trace: lowercase"), LogLevel::Trace);
    }

    #[test]
    fn returns_unknown_for_plain_lines() {
        assert_eq!(detect(""), LogLevel::Unknown);
        assert_eq!(detect("   "), LogLevel::Unknown);
        assert_eq!(detect("server started on :8080"), LogLevel::Unknown);
        assert_eq!(detect("GET /health 200 3ms"), LogLevel::Unknown);
        assert_eq!(detect("hello world"), LogLevel::Unknown);
    }

    #[test]
    fn ignores_level_words_embedded_in_longer_identifiers() {
        assert_eq!(detect("errors=0"), LogLevel::Unknown);
        assert_eq!(detect("debugger attached"), LogLevel::Unknown);
        assert_eq!(detect("tracing enabled"), LogLevel::Unknown);
        assert_eq!(detect("information_schema.tables"), LogLevel::Unknown);
        assert_eq!(detect("the warning_count column"), LogLevel::Unknown);
    }

    #[test]
    fn structured_field_wins_over_message_text() {
        // The message says "error" but the structured level is warn.
        assert_eq!(
            detect(r#"{"level":"warn","msg":"error connecting to db"}"#),
            LogLevel::Warn
        );
        assert_eq!(detect(r#"level=info msg="error handled" "#), LogLevel::Info);
    }

    #[test]
    fn only_the_first_96_bytes_are_scanned() {
        let far_away = format!("{}ERROR", " ".repeat(SCAN_LIMIT));
        assert_eq!(detect(&far_away), LogLevel::Unknown);

        let near_end = format!("{}ERROR", " ".repeat(SCAN_LIMIT - 5));
        assert_eq!(detect(&near_end), LogLevel::Error);
    }

    #[test]
    fn multibyte_characters_near_the_limit_do_not_panic() {
        // Byte 96 falls inside the second byte of `é`, so the window must shrink to 95 bytes.
        let line = format!("{}éERROR", "x".repeat(SCAN_LIMIT - 1));
        assert_eq!(detect(&line), LogLevel::Unknown);

        // A line made only of multibyte characters is still safe to scan.
        assert_eq!(detect(&"é".repeat(SCAN_LIMIT / 2)), LogLevel::Unknown);
        assert_eq!(detect(&format!("{}ERROR", "é".repeat(45))), LogLevel::Error);
    }

    #[test]
    fn level_serde_roundtrip() {
        for level in [
            LogLevel::Trace,
            LogLevel::Debug,
            LogLevel::Info,
            LogLevel::Warn,
            LogLevel::Error,
            LogLevel::Fatal,
            LogLevel::Unknown,
        ] {
            let json = serde_json::to_string(&level).unwrap();
            let back: LogLevel = serde_json::from_str(&json).unwrap();
            assert_eq!(back, level);
        }
        assert_eq!(LogLevel::default(), LogLevel::Unknown);
    }

    #[test]
    fn key_with_padding_and_quotes() {
        assert_eq!(detect(r#"  "level" : "error"  "#), LogLevel::Error);
        assert_eq!(detect("level = warn"), LogLevel::Warn);
        assert_eq!(detect("Level:\tinfo"), LogLevel::Info);
    }

    #[test]
    fn unrelated_field_values_are_not_levels() {
        assert_eq!(detect("level=verbose msg=x"), LogLevel::Unknown);
        assert_eq!(detect(r#"{"level":42}"#), LogLevel::Unknown);
        assert_eq!(detect("level_name=verbose"), LogLevel::Unknown);
    }
}
