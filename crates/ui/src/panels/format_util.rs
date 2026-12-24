//! Pure presentation helpers shared by the domain panels.
//!
//! Everything here is free of GPUI types so the formatting rules can be unit tested without a
//! window: the KV, queue, bucket and CI/CD panels all render values, sizes and durations through
//! these functions instead of growing their own copies.

/// Pretty-prints `input` when it is valid JSON.
///
/// The boolean reports whether the body was parsed as JSON. Invalid JSON (a plain string, a binary
/// placeholder, an empty editor) is returned unchanged so the caller can keep the user's bytes.
pub fn pretty_json_or_raw(input: &str) -> (String, bool) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(input) else {
        return (input.to_string(), false);
    };
    match serde_json::to_string_pretty(&value) {
        Ok(pretty) => (pretty, true),
        Err(_) => (input.to_string(), false),
    }
}

/// Formats a byte count with binary units and one decimal for everything above a kilobyte.
///
/// `0 B`, `512 B`, `1.4 KB`, `12.3 MB`, `2.1 GB`.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];

    if bytes < 1024 {
        return format!("{bytes} B");
    }

    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Formats a millisecond duration for a build or operation row.
///
/// `420 ms`, `12.4 s`, `3m 15s`, `1h 5m`.
pub fn human_duration(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms} ms");
    }
    if ms < 60_000 {
        return format!("{:.1} s", ms as f64 / 1_000.0);
    }

    let total_secs = ((ms as f64) / 1_000.0).round() as u64;
    let hours = total_secs / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m {seconds}s")
    }
}

/// Turns a user-typed key filter into a glob pattern for a key scan.
///
/// An empty filter scans everything (`*`). A filter that already contains a glob metacharacter
/// (`*`, `?`, `[`) is used verbatim, so `user:*` stays a prefix scan instead of becoming
/// `user:\**`. A plain string is escaped and gets a trailing `*` so typing `user:` keeps matching
/// as the user types.
pub fn normalize_scan_pattern(input: &str) -> String {
    if input.is_empty() {
        return "*".to_string();
    }
    if input.contains(['*', '?', '[']) {
        return input.to_string();
    }

    let mut pattern = String::with_capacity(input.len() + 2);
    for character in input.chars() {
        match character {
            // The branch above already established that `*`, `?` and `[` are absent; these are
            // the remaining metacharacters Redis' glob matcher interprets.
            '\\' | ']' | '^' | '-' => {
                pattern.push('\\');
                pattern.push(character);
            }
            other => pattern.push(other),
        }
    }
    pattern.push('*');
    pattern
}

/// Splits an object prefix into clickable breadcrumb segments.
///
/// Every pair is `(label, full_prefix_with_trailing_slash)`, so a breadcrumb can navigate to any
/// ancestor by assigning its full prefix. A leading, trailing or repeated `/` is ignored.
pub fn split_prefix_breadcrumbs(prefix: &str) -> Vec<(String, String)> {
    let mut crumbs = Vec::new();
    let mut full = String::new();
    for segment in prefix.split('/') {
        if segment.is_empty() {
            continue;
        }
        full.push_str(segment);
        full.push('/');
        crumbs.push((segment.to_string(), full.clone()));
    }
    crumbs
}

#[cfg(test)]
mod tests {
    use super::{
        human_bytes, human_duration, normalize_scan_pattern, pretty_json_or_raw,
        split_prefix_breadcrumbs,
    };

    #[test]
    fn valid_json_is_pretty_printed_and_reported() {
        let (pretty, is_json) = pretty_json_or_raw(r#"{"name":"kestrel","ports":[1,2]}"#);
        assert!(is_json);
        assert_eq!(
            pretty,
            "{\n  \"name\": \"kestrel\",\n  \"ports\": [\n    1,\n    2\n  ]\n}"
        );

        let (scalar, is_json) = pretty_json_or_raw("42");
        assert!(is_json);
        assert_eq!(scalar, "42");
    }

    #[test]
    fn invalid_json_is_returned_unchanged() {
        for raw in ["", "hello world", "{\"unterminated\":", "  plain text\n"] {
            let (text, is_json) = pretty_json_or_raw(raw);
            assert!(!is_json, "{raw:?} must not parse as JSON");
            assert_eq!(text, raw);
        }
    }

    #[test]
    fn byte_counts_use_binary_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert_eq!(human_bytes(1_434), "1.4 KB");
        assert_eq!(human_bytes(12_899_533), "12.3 MB");
        assert_eq!(human_bytes(2_254_857_830), "2.1 GB");
    }

    #[test]
    fn durations_read_like_a_build_row() {
        assert_eq!(human_duration(0), "0 ms");
        assert_eq!(human_duration(420), "420 ms");
        assert_eq!(human_duration(999), "999 ms");
        assert_eq!(human_duration(1_000), "1.0 s");
        assert_eq!(human_duration(12_400), "12.4 s");
        assert_eq!(human_duration(59_000), "59.0 s");
        assert_eq!(human_duration(195_000), "3m 15s");
        assert_eq!(human_duration(3_900_000), "1h 5m");
    }

    #[test]
    fn empty_scan_pattern_matches_everything() {
        assert_eq!(normalize_scan_pattern(""), "*");
    }

    #[test]
    fn explicit_globs_are_kept_verbatim() {
        assert_eq!(normalize_scan_pattern("user:*"), "user:*");
        assert_eq!(normalize_scan_pattern("user:?"), "user:?");
        assert_eq!(normalize_scan_pattern("user:[ab]"), "user:[ab]");
    }

    #[test]
    fn plain_filters_become_prefix_scans() {
        assert_eq!(normalize_scan_pattern("user:"), "user:*");
        assert_eq!(normalize_scan_pattern("session"), "session*");
    }

    #[test]
    fn glob_metacharacters_in_plain_filters_are_escaped() {
        assert_eq!(normalize_scan_pattern(r"a\b"), r"a\\b*");
        assert_eq!(normalize_scan_pattern("a]b"), r"a\]b*");
        assert_eq!(normalize_scan_pattern("a-b"), r"a\-b*");
        assert_eq!(normalize_scan_pattern("a^b"), r"a\^b*");
    }

    #[test]
    fn breadcrumbs_carry_the_full_prefix() {
        assert_eq!(
            split_prefix_breadcrumbs("photos/2024/01/"),
            vec![
                ("photos".to_string(), "photos/".to_string()),
                ("2024".to_string(), "photos/2024/".to_string()),
                ("01".to_string(), "photos/2024/01/".to_string()),
            ]
        );
        assert_eq!(
            split_prefix_breadcrumbs("/photos//2024"),
            vec![
                ("photos".to_string(), "photos/".to_string()),
                ("2024".to_string(), "photos/2024/".to_string()),
            ]
        );
    }

    #[test]
    fn empty_prefixes_have_no_breadcrumbs() {
        assert!(split_prefix_breadcrumbs("").is_empty());
        assert!(split_prefix_breadcrumbs("/").is_empty());
    }
}
