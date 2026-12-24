//! CSV and JSON export helpers for query results.
//!
//! The writers stream row by row so a large result never has to be materialized a second time in
//! memory. Values are formatted exactly like the UI displays them (`Null`, `Bytes`, floats) with
//! the usual export conventions layered on top (custom NULL text, hex bytea, JSON-safe floats).

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{self, BufWriter, Write};

use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::Value;

use crate::provider::{CellValue, TabularResult};

/// Formatting options for [`write_csv`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvOptions {
    /// Field separator (`,` by default).
    pub delimiter: u8,
    /// Text written for SQL `NULL` (empty by default).
    pub null_as: String,
    /// Whether to prefix the output with a UTF-8 byte-order mark.
    pub bom: bool,
    /// Whether rows are terminated with CRLF instead of LF.
    pub crlf: bool,
}

impl Default for CsvOptions {
    fn default() -> Self {
        Self {
            delimiter: b',',
            null_as: String::new(),
            bom: false,
            crlf: true,
        }
    }
}

/// Formats bytes as a PostgreSQL hex literal (`\xdeadbeef`, lower case).
pub fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("\\x");
    for byte in bytes {
        // Writing to a `String` cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Quotes a CSV field when it contains the delimiter, a quote, a line break or surrounding
/// whitespace.
///
/// Embedded quotes are doubled, as required by RFC 4180.
pub fn csv_field(value: &str, delimiter: u8) -> Cow<'_, str> {
    let needs_quotes = value.as_bytes().contains(&delimiter)
        || value.contains('"')
        || value.contains('\r')
        || value.contains('\n')
        || value.starts_with(char::is_whitespace)
        || value.ends_with(char::is_whitespace);

    if !needs_quotes {
        return Cow::Borrowed(value);
    }

    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for character in value.chars() {
        if character == '"' {
            quoted.push('"');
        }
        quoted.push(character);
    }
    quoted.push('"');
    Cow::Owned(quoted)
}

/// Writes `result` as CSV, including a header row.
///
/// The output always ends with a line terminator. A result without columns and without rows
/// produces no output beyond the optional BOM.
pub fn write_csv<W: Write>(
    writer: W,
    result: &TabularResult,
    options: &CsvOptions,
) -> io::Result<()> {
    let mut writer = BufWriter::new(writer);

    if options.bom {
        writer.write_all(&[0xEF, 0xBB, 0xBF])?;
    }

    if result.columns.is_empty() && result.rows.is_empty() {
        return writer.flush();
    }

    let newline: &[u8] = if options.crlf { b"\r\n" } else { b"\n" };
    let delimiter = [options.delimiter];

    for (index, column) in result.columns.iter().enumerate() {
        if index > 0 {
            writer.write_all(&delimiter)?;
        }
        writer.write_all(csv_field(&column.name, options.delimiter).as_bytes())?;
    }
    writer.write_all(newline)?;

    for row in &result.rows {
        for index in 0..result.columns.len() {
            if index > 0 {
                writer.write_all(&delimiter)?;
            }
            let text = match row.get(index) {
                Some(CellValue::Null) | None => options.null_as.clone(),
                Some(CellValue::Bytes(bytes)) => hex_bytes(bytes),
                Some(value) => value.to_string(),
            };
            writer.write_all(csv_field(&text, options.delimiter).as_bytes())?;
        }
        writer.write_all(newline)?;
    }

    writer.flush()
}

/// Converts a cell to JSON, preserving non-finite floats as strings.
pub fn cell_to_json(value: &CellValue) -> Value {
    match value {
        CellValue::Null => Value::Null,
        CellValue::Bool(value) => Value::Bool(*value),
        CellValue::Int(value) => Value::Number((*value).into()),
        CellValue::Float(value) => serde_json::Number::from_f64(*value)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(float_label(*value).to_string())),
        CellValue::Text(value) | CellValue::Other(value) => Value::String(value.to_string()),
        CellValue::Bytes(value) => Value::String(hex_bytes(value)),
    }
}

/// Writes `result` as a pretty-printed JSON array of objects.
///
/// Duplicate column names are disambiguated (`id`, `id_2`, `id_3`, ...) so every row serializes
/// to an object with a unique key per column.
pub fn write_json<W: Write>(mut writer: W, result: &TabularResult) -> io::Result<()> {
    let names = unique_column_names(result);
    let rows = JsonRows {
        names: &names,
        rows: &result.rows,
    };
    serde_json::to_writer_pretty(&mut writer, &rows).map_err(io::Error::other)?;
    // Flushing explicitly surfaces I/O errors that would otherwise only appear (or vanish) when
    // the caller drops its writer.
    writer.flush()
}

fn float_label(value: f64) -> &'static str {
    if value.is_nan() {
        "NaN"
    } else if value.is_sign_positive() {
        "Infinity"
    } else {
        "-Infinity"
    }
}

fn unique_column_names(result: &TabularResult) -> Vec<String> {
    let mut used = HashSet::with_capacity(result.columns.len());
    let mut names = Vec::with_capacity(result.columns.len());

    for column in &result.columns {
        let base = column.name.clone();
        let mut candidate = base.clone();
        let mut suffix = 2;
        while !used.insert(candidate.clone()) {
            candidate = format!("{base}_{suffix}");
            suffix += 1;
        }
        names.push(candidate);
    }

    names
}

struct JsonRows<'a> {
    names: &'a [String],
    rows: &'a [Vec<CellValue>],
}

impl Serialize for JsonRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.rows.len()))?;
        for row in self.rows {
            sequence.serialize_element(&JsonRow {
                names: self.names,
                values: row,
            })?;
        }
        sequence.end()
    }
}

struct JsonRow<'a> {
    names: &'a [String],
    values: &'a [CellValue],
}

impl Serialize for JsonRow<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.names.len()))?;
        for (index, name) in self.names.iter().enumerate() {
            match self.values.get(index) {
                Some(value) => map.serialize_entry(name, &cell_to_json(value))?,
                None => map.serialize_entry(name, &Value::Null)?,
            }
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::provider::ColumnMeta;

    fn text(value: &str) -> CellValue {
        CellValue::text(value)
    }

    fn csv_out(result: &TabularResult, options: &CsvOptions) -> String {
        let mut buffer = Vec::new();
        write_csv(&mut buffer, result, options).unwrap();
        String::from_utf8(buffer).unwrap()
    }

    #[test]
    fn csv_defaults_match_documented_values() {
        let options = CsvOptions::default();
        assert_eq!(options.delimiter, b',');
        assert_eq!(options.null_as, "");
        assert!(!options.bom);
        assert!(options.crlf);
    }

    #[test]
    fn csv_field_leaves_plain_text_borrowed() {
        assert!(matches!(csv_field("hello", b','), Cow::Borrowed("hello")));
        assert_eq!(csv_field("hello", b','), "hello");
        assert_eq!(csv_field("türkçe", b','), "türkçe");
        assert_eq!(csv_field("a-b_c", b','), "a-b_c");
    }

    #[test]
    fn csv_field_quotes_delimiter() {
        assert_eq!(csv_field("a,b", b','), "\"a,b\"");
        assert_eq!(csv_field("a;b", b';'), "\"a;b\"");
        assert_eq!(csv_field("a;b", b','), "a;b");
    }

    #[test]
    fn csv_field_doubles_quotes() {
        assert_eq!(csv_field("say \"hi\"", b','), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("\"", b','), "\"\"\"\"");
    }

    #[test]
    fn csv_field_quotes_line_breaks_and_whitespace() {
        assert_eq!(csv_field("a\nb", b','), "\"a\nb\"");
        assert_eq!(csv_field("a\rb", b','), "\"a\rb\"");
        assert_eq!(csv_field(" padded", b','), "\" padded\"");
        assert_eq!(csv_field("padded ", b','), "\"padded \"");
        assert_eq!(csv_field("\ttab", b','), "\"\ttab\"");
    }

    #[test]
    fn csv_writes_unicode_null_and_bytes() {
        let result = TabularResult::new(
            vec![
                ColumnMeta::new("ad"),
                ColumnMeta::new("veri"),
                ColumnMeta::new("blob"),
            ],
            vec![vec![
                text("Ayşe"),
                CellValue::Null,
                CellValue::Bytes(Arc::from(&[0xde, 0xad][..])),
            ]],
        );
        let options = CsvOptions {
            null_as: "NULL".to_string(),
            ..CsvOptions::default()
        };

        assert_eq!(
            csv_out(&result, &options),
            "ad,veri,blob\r\nAyşe,NULL,\\xdead\r\n"
        );
    }

    #[test]
    fn csv_empty_result_writes_header_only() {
        let result =
            TabularResult::new(vec![ColumnMeta::new("id"), ColumnMeta::new("name")], vec![]);
        assert_eq!(csv_out(&result, &CsvOptions::default()), "id,name\r\n");
    }

    #[test]
    fn csv_fully_empty_result_writes_nothing() {
        let result = TabularResult::empty();
        assert_eq!(csv_out(&result, &CsvOptions::default()), "");
    }

    #[test]
    fn csv_bom_and_lf_options() {
        let result = TabularResult::new(vec![ColumnMeta::new("id")], vec![vec![CellValue::Int(1)]]);
        let options = CsvOptions {
            bom: true,
            crlf: false,
            ..CsvOptions::default()
        };
        let bytes = {
            let mut buffer = Vec::new();
            write_csv(&mut buffer, &result, &options).unwrap();
            buffer
        };
        assert_eq!(&bytes[..3], &[0xEF, 0xBB, 0xBF]);
        assert_eq!(&bytes[3..], b"id\n1\n");
    }

    #[test]
    fn csv_custom_delimiter_is_escaped_in_fields() {
        let result = TabularResult::new(
            vec![ColumnMeta::new("a"), ColumnMeta::new("b")],
            vec![vec![text("x;y"), text("plain")]],
        );
        let options = CsvOptions {
            delimiter: b';',
            ..CsvOptions::default()
        };
        assert_eq!(csv_out(&result, &options), "a;b\r\n\"x;y\";plain\r\n");
    }

    #[test]
    fn hex_bytes_is_lowercase_with_prefix() {
        assert_eq!(hex_bytes(&[]), "\\x");
        assert_eq!(hex_bytes(&[0x00, 0xAB, 0xFF]), "\\x00abff");
    }

    #[test]
    fn cell_to_json_covers_scalar_variants() {
        assert_eq!(cell_to_json(&CellValue::Null), Value::Null);
        assert_eq!(cell_to_json(&CellValue::Bool(true)), Value::Bool(true));
        assert_eq!(cell_to_json(&CellValue::Int(-7)), Value::from(-7));
        assert_eq!(cell_to_json(&CellValue::Float(1.5)), Value::from(1.5));
        assert_eq!(cell_to_json(&text("hi")), Value::String("hi".into()));
        assert_eq!(
            cell_to_json(&CellValue::other("x")),
            Value::String("x".into())
        );
        assert_eq!(
            cell_to_json(&CellValue::Bytes(Arc::from(&[1u8, 2][..]))),
            Value::String("\\x0102".into())
        );
    }

    #[test]
    fn cell_to_json_maps_non_finite_floats_to_strings() {
        assert_eq!(
            cell_to_json(&CellValue::Float(f64::NAN)),
            Value::String("NaN".into())
        );
        assert_eq!(
            cell_to_json(&CellValue::Float(f64::INFINITY)),
            Value::String("Infinity".into())
        );
        assert_eq!(
            cell_to_json(&CellValue::Float(f64::NEG_INFINITY)),
            Value::String("-Infinity".into())
        );
    }

    fn json_out(result: &TabularResult) -> String {
        let mut buffer = Vec::new();
        write_json(&mut buffer, result).unwrap();
        String::from_utf8(buffer).unwrap()
    }

    #[test]
    fn json_roundtrips_and_preserves_types() {
        let result = TabularResult::new(
            vec![
                ColumnMeta::new("id"),
                ColumnMeta::new("name"),
                ColumnMeta::new("active"),
            ],
            vec![
                vec![CellValue::Int(1), text("Ayşe"), CellValue::Bool(true)],
                vec![CellValue::Int(2), CellValue::Null, CellValue::Bool(false)],
            ],
        );
        let json = json_out(&result);
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                { "id": 1, "name": "Ayşe", "active": true },
                { "id": 2, "name": null, "active": false },
            ])
        );
    }

    #[test]
    fn json_duplicate_columns_are_disambiguated() {
        let result = TabularResult::new(
            vec![
                ColumnMeta::new("id"),
                ColumnMeta::new("id"),
                ColumnMeta::new("id"),
            ],
            vec![vec![
                CellValue::Int(1),
                CellValue::Int(2),
                CellValue::Int(3),
            ]],
        );
        let parsed: Value = serde_json::from_str(&json_out(&result)).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([{ "id": 1, "id_2": 2, "id_3": 3 }])
        );
    }

    #[test]
    fn json_empty_result_is_an_empty_array() {
        let result = TabularResult::new(vec![ColumnMeta::new("id")], vec![]);
        assert_eq!(json_out(&result), "[]");
        assert_eq!(
            serde_json::from_str::<Value>("[]").unwrap(),
            Value::Array(vec![])
        );
    }

    #[test]
    fn json_non_finite_floats_stay_readable() {
        let result = TabularResult::new(
            vec![ColumnMeta::new("v")],
            vec![vec![CellValue::Float(f64::INFINITY)]],
        );
        let parsed: Value = serde_json::from_str(&json_out(&result)).unwrap();
        assert_eq!(parsed, serde_json::json!([{ "v": "Infinity" }]));
    }

    /// Accepts every write and fails only on flush.
    struct FlushFailure;

    impl Write for FlushFailure {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("flush failed"))
        }
    }

    #[test]
    fn json_reports_flush_errors_instead_of_swallowing_them() {
        let result = TabularResult::new(vec![ColumnMeta::new("id")], vec![vec![CellValue::Int(1)]]);
        let error = write_json(FlushFailure, &result).expect_err("flush errors must surface");
        assert_eq!(error.to_string(), "flush failed");
    }
}
