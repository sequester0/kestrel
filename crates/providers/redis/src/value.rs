//! Pure helpers shared by the Redis provider: keyspace parsing, cursor normalization and JSON
//! rendering of collection values.
//!
//! Everything here is I/O free so it can be unit tested without a server.

use std::collections::BTreeMap;

use kestrel_core::{CellValue, CoreError, CoreResult};
use serde_json::Value;

/// Default number of bytes read from a string key when the caller does not set a limit.
pub const DEFAULT_MAX_BYTES: usize = 1_048_576;

/// Number of members requested per collection page (`HSCAN`, `SSCAN`, ...).
pub const COLLECTION_PAGE: u64 = 100;

/// Number of members requested by an `LRANGE`/`ZRANGE` page.
pub const RANGE_PAGE: usize = 1_000;

/// Last index of an `LRANGE`/`ZRANGE` page (inclusive), giving [`RANGE_PAGE`] entries.
pub const RANGE_LAST: i64 = RANGE_PAGE as i64 - 1;

/// Number of stream entries read by `XRANGE`.
pub const STREAM_PAGE: usize = 100;

/// Validates an optional Redis `INFO` section name.
///
/// Blank input means "all sections". Non-blank names must be plain ASCII alphanumeric strings so
/// a caller cannot inject extra Redis commands or arguments.
pub fn normalize_info_section(section: Option<&str>) -> CoreResult<Option<&str>> {
    let Some(section) = section.map(str::trim).filter(|section| !section.is_empty()) else {
        return Ok(None);
    };
    if section.chars().all(|ch| ch.is_ascii_alphanumeric()) {
        Ok(Some(section))
    } else {
        Err(CoreError::InvalidProfile(format!(
            "invalid Redis INFO section `{section}`"
        )))
    }
}

/// Redis command that reports the number of elements in a collection key type.
pub fn collection_length_command(type_name: &str) -> Option<&'static str> {
    match type_name {
        "hash" => Some("HLEN"),
        "set" => Some("SCARD"),
        "zset" => Some("ZCARD"),
        "list" => Some("LLEN"),
        "stream" => Some("XLEN"),
        _ => None,
    }
}

/// Converts a Redis integer count reply into an unsigned element count.
pub fn count_to_u64(count: i64) -> u64 {
    u64::try_from(count).unwrap_or(0)
}

/// Parses the `INFO keyspace` section into `database index -> key count`.
///
/// Redis only lists non-empty databases, for example:
///
/// ```text
/// # Keyspace
/// db0:keys=42,expires=3,avg_ttl=0
/// db3:keys=1,expires=0,avg_ttl=0
/// ```
pub fn parse_keyspace(info: &str) -> BTreeMap<u32, u64> {
    let mut databases = BTreeMap::new();

    for line in info.lines() {
        let Some(rest) = line.trim().strip_prefix("db") else {
            continue;
        };
        let Some((index, fields)) = rest.split_once(':') else {
            continue;
        };
        let Ok(index) = index.parse::<u32>() else {
            continue;
        };

        for field in fields.split(',') {
            if let Some(value) = field.trim().strip_prefix("keys=") {
                if let Ok(keys) = value.parse::<u64>() {
                    databases.insert(index, keys);
                }
                break;
            }
        }
    }

    databases
}

/// Converts a Redis scan cursor string to `None` when the scan is complete.
pub fn normalize_cursor(cursor: &str) -> Option<String> {
    let cursor = cursor.trim();
    if cursor.is_empty() || cursor == "0" {
        None
    } else {
        Some(cursor.to_string())
    }
}

/// Parses a scan cursor, treating absent/blank input as the start cursor `0`.
pub fn parse_cursor(cursor: Option<&str>) -> CoreResult<u64> {
    let Some(cursor) = cursor.map(str::trim).filter(|cursor| !cursor.is_empty()) else {
        return Ok(0);
    };
    cursor.parse::<u64>().map_err(|_| {
        kestrel_core::CoreError::Provider(format!("invalid Redis scan cursor `{cursor}`"))
    })
}

/// Converts a `PTTL` result into whole seconds for [`kestrel_core::KvValue::ttl_secs`].
///
/// `-1` means "no expiration"; every other negative value is treated the same. Positive
/// milliseconds are rounded up so a key that expires in 400 ms reports `1` instead of `0`.
pub fn ttl_seconds(pttl: i64) -> Option<i64> {
    if pttl < 0 {
        None
    } else {
        Some((pttl.saturating_add(999)) / 1_000)
    }
}

/// Renders a JSON value as pretty printed text.
pub fn pretty_json(value: &Value) -> CoreResult<String> {
    Ok(serde_json::to_string_pretty(value)?)
}

/// Builds a JSON object from hash fields, sorted for stable display.
pub fn object_json(fields: BTreeMap<String, String>) -> Value {
    let mut object = serde_json::Map::with_capacity(fields.len());
    for (field, value) in fields {
        object.insert(field, Value::String(value));
    }
    Value::Object(object)
}

/// Builds a JSON string array from a list or set page.
pub fn array_json(members: impl IntoIterator<Item = String>) -> Value {
    Value::Array(members.into_iter().map(Value::String).collect())
}

/// Renders raw Redis key bytes as text, replacing invalid UTF-8 sequences.
///
/// Redis keys are arbitrary byte strings; lossy decoding keeps one binary key from failing an
/// entire `SCAN` page.
pub fn key_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Renders a raw Redis collection member as text.
///
/// Valid UTF-8 is returned verbatim; invalid bytes are rendered as lowercase hex (`0x...`) so
/// binary members stay distinguishable instead of failing the whole `get()`.
pub fn member_text(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let bytes = err.into_bytes();
            let mut hex = String::with_capacity(2 + bytes.len() * 2);
            hex.push_str("0x");
            for byte in bytes {
                hex.push(HEX[(byte >> 4) as usize] as char);
                hex.push(HEX[(byte & 0x0f) as usize] as char);
            }
            hex
        }
    }
}

/// Builds the JSON value shown for a string key.
///
/// Valid UTF-8 is rendered as text; binary payloads fall back to [`CellValue::Bytes`].
pub fn string_value(bytes: Vec<u8>) -> CellValue {
    match String::from_utf8(bytes) {
        Ok(text) => CellValue::Text(text.into()),
        Err(err) => CellValue::Bytes(err.into_bytes().into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_section_validation_accepts_only_safe_section_names() {
        assert_eq!(normalize_info_section(None).unwrap(), None);
        assert_eq!(normalize_info_section(Some("  ")).unwrap(), None);
        assert_eq!(
            normalize_info_section(Some(" memory ")).unwrap(),
            Some("memory")
        );
        assert_eq!(
            normalize_info_section(Some("commandstats")).unwrap(),
            Some("commandstats")
        );

        for invalid in [
            "mem\nory",
            "memory\r\nFLUSHALL",
            "server info",
            "keyspace;FLUSHALL",
            "keyspace,all",
        ] {
            let err = normalize_info_section(Some(invalid))
                .expect_err("unsafe INFO sections must be rejected");
            assert!(matches!(err, CoreError::InvalidProfile(_)), "{invalid}");
        }
    }

    #[test]
    fn collection_types_map_to_their_length_commands() {
        assert_eq!(collection_length_command("hash"), Some("HLEN"));
        assert_eq!(collection_length_command("set"), Some("SCARD"));
        assert_eq!(collection_length_command("zset"), Some("ZCARD"));
        assert_eq!(collection_length_command("list"), Some("LLEN"));
        assert_eq!(collection_length_command("stream"), Some("XLEN"));
        assert_eq!(collection_length_command("string"), None);
        assert_eq!(collection_length_command("none"), None);
    }

    #[test]
    fn redis_counts_convert_to_unsigned_sizes() {
        assert_eq!(count_to_u64(0), 0);
        assert_eq!(count_to_u64(42), 42);
        assert_eq!(count_to_u64(-1), 0);
    }

    #[test]
    fn keyspace_parser_reads_key_counts() {
        let info = "\
# Keyspace
db0:keys=42,expires=3,avg_ttl=0
db2:keys=0,expires=0,avg_ttl=0
db7:keys=1000000,expires=1,avg_ttl=1200
";
        let databases = parse_keyspace(info);
        assert_eq!(databases.get(&0), Some(&42));
        assert_eq!(databases.get(&2), Some(&0));
        assert_eq!(databases.get(&7), Some(&1_000_000));
        assert_eq!(databases.len(), 3);
    }

    #[test]
    fn keyspace_parser_ignores_noise_and_is_case_sensitive() {
        let info = "\
# Keyspace
db0:keys=1
DB1:keys=2
dbx:keys=3
db2:expires=4
db3:keys=not-a-number
db4:keys=5,expires=1
";
        let databases = parse_keyspace(info);
        assert_eq!(databases.len(), 2);
        assert_eq!(databases.get(&0), Some(&1));
        assert_eq!(databases.get(&4), Some(&5));
    }

    #[test]
    fn empty_keyspace_is_empty() {
        assert!(parse_keyspace("").is_empty());
        assert!(parse_keyspace("# Keyspace\n").is_empty());
    }

    #[test]
    fn cursors_normalize_zero_to_none() {
        assert_eq!(normalize_cursor("0"), None);
        assert_eq!(normalize_cursor(" 0 "), None);
        assert_eq!(normalize_cursor(""), None);
        assert_eq!(normalize_cursor("17"), Some("17".to_string()));
    }

    #[test]
    fn cursor_parsing_defaults_and_rejects_garbage() {
        assert_eq!(parse_cursor(None).unwrap(), 0);
        assert_eq!(parse_cursor(Some("  ")).unwrap(), 0);
        assert_eq!(parse_cursor(Some("12")).unwrap(), 12);
        assert!(parse_cursor(Some("-1")).is_err());
        assert!(parse_cursor(Some("nope")).is_err());
    }

    #[test]
    fn ttl_seconds_rounds_up_and_handles_missing_expiry() {
        assert_eq!(ttl_seconds(-1), None);
        assert_eq!(ttl_seconds(-2), None);
        assert_eq!(ttl_seconds(0), Some(0));
        assert_eq!(ttl_seconds(400), Some(1));
        assert_eq!(ttl_seconds(1_000), Some(1));
        assert_eq!(ttl_seconds(1_001), Some(2));
    }

    #[test]
    fn object_json_sorts_fields() {
        let value = object_json(BTreeMap::from([
            ("b".to_string(), "2".to_string()),
            ("a".to_string(), "1".to_string()),
        ]));
        assert_eq!(value, serde_json::json!({"a": "1", "b": "2"}));
    }

    #[test]
    fn array_json_preserves_order() {
        let value = array_json(vec!["one".to_string(), "two".to_string()]);
        assert_eq!(value, serde_json::json!(["one", "two"]));
    }

    #[test]
    fn non_utf8_keys_are_decoded_lossily() {
        assert_eq!(key_text(b"user:1"), "user:1");
        assert_eq!(key_text(&[b'k', 0xff, b'1']), "k\u{fffd}1");
    }

    #[test]
    fn collection_members_fall_back_to_hex_for_invalid_utf8() {
        assert_eq!(member_text("héllo".as_bytes().to_vec()), "héllo");
        assert_eq!(member_text(vec![0xff, 0x00, 0xfe]), "0xff00fe");
    }

    #[test]
    fn string_values_split_text_and_binary() {
        assert_eq!(
            string_value(b"hello".to_vec()),
            CellValue::Text("hello".into())
        );
        assert_eq!(
            string_value(vec![0xff, 0xfe]),
            CellValue::Bytes(vec![0xff, 0xfe].into())
        );
    }

    #[test]
    fn pretty_json_is_indented() {
        let json = pretty_json(&serde_json::json!({"a": 1})).unwrap();
        assert_eq!(json, "{\n  \"a\": 1\n}");
    }
}
