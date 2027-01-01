//! Decoding of ClickHouse `JSONCompact` responses into Kestrel values.

use std::sync::Arc;

use kestrel_core::{CellValue, ColumnMeta, CoreError, CoreResult};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
struct JsonCompact {
    #[serde(default)]
    meta: Vec<JsonMeta>,
    #[serde(default)]
    data: Vec<Vec<Value>>,
    #[serde(default)]
    exception: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JsonMeta {
    name: String,
    #[serde(rename = "type")]
    type_name: String,
}

/// Decoded tabular response.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedResult {
    /// Column metadata derived from ClickHouse's `meta` array.
    pub columns: Vec<ColumnMeta>,
    /// Row-major values.
    pub rows: Vec<Vec<CellValue>>,
    /// Whether rows were dropped because they exceeded the requested maximum.
    pub truncated: bool,
}

/// Parses a ClickHouse `JSONCompact` body and caps the returned rows at `max_rows`.
pub fn decode_json_compact(body: &str, max_rows: usize) -> CoreResult<DecodedResult> {
    let parsed: JsonCompact = serde_json::from_str(body).map_err(|error| {
        CoreError::Provider(format!("invalid ClickHouse JSONCompact response: {error}"))
    })?;

    if let Some(exception) = parsed
        .exception
        .as_deref()
        .map(str::trim)
        .filter(|exception| !exception.is_empty())
    {
        return Err(CoreError::Query(format!(
            "ClickHouse reported an exception in a successful response: {}",
            truncate_exception(exception)
        )));
    }

    let columns: Vec<ColumnMeta> = parsed
        .meta
        .iter()
        .map(|meta| ColumnMeta {
            name: meta.name.clone(),
            nullable: Some(type_is_nullable(&meta.type_name)),
            type_name: Some(meta.type_name.clone()),
        })
        .collect();

    let truncated = parsed.data.len() > max_rows;
    let rows = parsed
        .data
        .iter()
        .take(max_rows)
        .map(|row| {
            columns
                .iter()
                .enumerate()
                .map(|(index, column)| {
                    let value = row.get(index).unwrap_or(&Value::Null);
                    decode_value(value, column.type_name.as_deref().unwrap_or(""))
                })
                .collect()
        })
        .collect();

    Ok(DecodedResult {
        columns,
        rows,
        truncated,
    })
}

/// Returns whether a ClickHouse type is nullable at the top level.
pub fn type_is_nullable(type_name: &str) -> bool {
    let (nullable, _) = split_type(type_name);
    nullable
}

fn split_type(type_name: &str) -> (bool, &str) {
    let mut current = type_name.trim();
    let mut nullable = false;
    loop {
        if let Some(inner) = strip_call(current, "Nullable") {
            nullable = true;
            current = inner.trim();
            continue;
        }
        if let Some(inner) = strip_call(current, "LowCardinality") {
            current = inner.trim();
            continue;
        }
        if let Some(inner) = strip_call(current, "SimpleAggregateFunction") {
            current = inner
                .rsplit_once(',')
                .map(|(_, value_type)| value_type.trim())
                .unwrap_or(inner.trim());
            continue;
        }
        break;
    }
    (nullable, current)
}

fn strip_call<'a>(type_name: &'a str, name: &str) -> Option<&'a str> {
    let prefix = type_name.get(..name.len())?;
    if !prefix.eq_ignore_ascii_case(name) {
        return None;
    }
    let rest = type_name.get(name.len()..)?;
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    Some(inner)
}

fn base_type(type_name: &str) -> &str {
    type_name
        .split_once('(')
        .map_or(type_name, |(base, _)| base)
        .trim()
}

fn decode_value(value: &Value, type_name: &str) -> CellValue {
    if value.is_null() {
        return CellValue::Null;
    }
    let (_, inner) = split_type(type_name);
    let base = base_type(inner);

    if base.eq_ignore_ascii_case("Bool") {
        return value
            .as_bool()
            .map(CellValue::Bool)
            .unwrap_or_else(|| other(value));
    }

    if matches!(
        base.to_ascii_uppercase().as_str(),
        "INT8"
            | "INT16"
            | "INT32"
            | "INT64"
            | "INT128"
            | "INT256"
            | "UINT8"
            | "UINT16"
            | "UINT32"
            | "UINT64"
            | "UINT128"
            | "UINT256"
    ) {
        // ClickHouse quotes 64-bit and wider integers in JSON by default; parse only when the
        // value fits in Kestrel's i64 integer cell, keeping larger values lossless as text.
        if let Some(value) = value.as_i64() {
            return CellValue::Int(value);
        }
        if let Some(text) = value.as_str() {
            if let Ok(parsed) = text.parse::<i64>() {
                return CellValue::Int(parsed);
            }
            return CellValue::text(text);
        }
        return CellValue::text(value.to_string());
    }

    if matches!(base.to_ascii_uppercase().as_str(), "FLOAT32" | "FLOAT64") {
        if let Some(value) = value.as_f64() {
            return CellValue::Float(value);
        }
        if let Some(text) = value.as_str()
            && let Ok(parsed) = text.parse::<f64>()
        {
            return CellValue::Float(parsed);
        }
        return CellValue::text(value.to_string());
    }

    let upper = base.to_ascii_uppercase();
    if upper == "DECIMAL"
        || upper.starts_with("DECIMAL")
        || matches!(
            upper.as_str(),
            "STRING"
                | "FIXEDSTRING"
                | "DATE"
                | "DATE32"
                | "DATETIME"
                | "DATETIME64"
                | "UUID"
                | "IPV4"
                | "IPV6"
        )
        || upper.starts_with("ENUM")
    {
        return CellValue::text(value_text(value));
    }

    if matches!(
        upper.as_str(),
        "ARRAY" | "TUPLE" | "MAP" | "NESTED" | "JSON" | "VARIANT" | "DYNAMIC"
    ) {
        return other(value);
    }

    match value {
        Value::String(text) => CellValue::text(text.clone()),
        Value::Bool(flag) => CellValue::Bool(*flag),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                CellValue::Int(integer)
            } else if let Some(float) = number.as_f64() {
                CellValue::Float(float)
            } else {
                CellValue::text(number.to_string())
            }
        }
        _ => other(value),
    }
}

fn truncate_exception(exception: &str) -> String {
    let collapsed = exception.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 240 {
        return collapsed;
    }
    let mut snippet: String = collapsed.chars().take(239).collect();
    snippet.push('…');
    snippet
}

fn value_text(value: &Value) -> Arc<str> {
    match value {
        Value::String(text) => Arc::from(text.as_str()),
        Value::Number(number) => Arc::from(number.to_string()),
        Value::Bool(flag) => Arc::from(if *flag { "true" } else { "false" }),
        Value::Null => Arc::from("NULL"),
        other => Arc::from(other.to_string()),
    }
}

fn other(value: &Value) -> CellValue {
    CellValue::other(value.to_string())
}

/// Extracts a metadata cell as text, ignoring SQL NULL.
pub fn cell_text(cell: &CellValue) -> Option<String> {
    if cell.is_null() {
        None
    } else {
        Some(cell.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_columns_nulls_and_core_types() {
        let body = r#"{
            "meta": [
                {"name": "id", "type": "UInt64"},
                {"name": "name", "type": "Nullable(String)"},
                {"name": "score", "type": "Float64"},
                {"name": "active", "type": "Bool"},
                {"name": "amount", "type": "Decimal(18,2)"},
                {"name": "when", "type": "DateTime64(3)"},
                {"name": "tags", "type": "Array(String)"}
            ],
            "data": [
                ["18446744073709551615", null, 1.5, true, "12.34", "2026-12-30 10:00:00.000", ["a","b"]]
            ],
            "rows": 1
        }"#;
        let result = decode_json_compact(body, 100).unwrap();

        assert_eq!(result.columns.len(), 7);
        assert_eq!(result.columns[0].name, "id");
        assert_eq!(result.columns[0].type_name.as_deref(), Some("UInt64"));
        assert_eq!(result.columns[0].nullable, Some(false));
        assert_eq!(result.columns[1].nullable, Some(true));
        assert!(!result.truncated);

        let row = &result.rows[0];
        assert_eq!(row[0], CellValue::text("18446744073709551615"));
        assert_eq!(row[1], CellValue::Null);
        assert_eq!(row[2], CellValue::Float(1.5));
        assert_eq!(row[3], CellValue::Bool(true));
        assert_eq!(row[4], CellValue::text("12.34"));
        assert_eq!(row[5], CellValue::text("2026-12-30 10:00:00.000"));
        assert_eq!(row[6], CellValue::Other(Arc::from(r#"["a","b"]"#)));
    }

    #[test]
    fn decodes_low_cardinality_and_simple_aggregate_wrappers() {
        let body = r#"{
            "meta": [
                {"name": "lc", "type": "LowCardinality(Nullable(String))"},
                {"name": "agg", "type": "SimpleAggregateFunction(sum, UInt64)"},
                {"name": "int64", "type": "Int64"}
            ],
            "data": [[null, "42", 9223372036854775807]]
        }"#;
        let result = decode_json_compact(body, 10).unwrap();
        assert_eq!(result.columns[0].nullable, Some(true));
        assert_eq!(result.rows[0][0], CellValue::Null);
        assert_eq!(result.rows[0][1], CellValue::Int(42));
        assert_eq!(result.rows[0][2], CellValue::Int(i64::MAX));
    }

    #[test]
    fn caps_rows_and_marks_truncated() {
        let body = r#"{
            "meta": [{"name": "n", "type": "UInt8"}],
            "data": [[1],[2],[3]]
        }"#;
        let result = decode_json_compact(body, 2).unwrap();
        assert_eq!(result.rows.len(), 2);
        assert!(result.truncated);

        let result = decode_json_compact(body, 3).unwrap();
        assert_eq!(result.rows.len(), 3);
        assert!(!result.truncated);
    }

    #[test]
    fn rejects_json_compact_responses_with_an_exception() {
        let body = r#"{
            "meta": [{"name": "n", "type": "UInt8"}],
            "data": [[1]],
            "exception": "Code: 241. DB::Exception: Memory limit exceeded"
        }"#;
        let error = decode_json_compact(body, 10).unwrap_err();
        assert!(matches!(error, CoreError::Query(_)), "{error}");
        assert!(
            error.to_string().contains("Memory limit exceeded"),
            "{error}"
        );

        let body = r#"{"meta": [{"name": "n", "type": "UInt8"}], "data": [[1]], "exception": ""}"#;
        assert!(decode_json_compact(body, 10).is_ok());
    }

    #[test]
    fn handles_empty_results_and_invalid_json() {
        let result =
            decode_json_compact(r#"{"meta":[{"name":"n","type":"UInt8"}],"data":[]}"#, 5).unwrap();
        assert_eq!(result.rows.len(), 0);
        assert_eq!(result.columns.len(), 1);

        assert!(matches!(
            decode_json_compact("not json", 5),
            Err(CoreError::Provider(_))
        ));
    }

    #[test]
    fn nullable_detection_handles_nested_types() {
        assert!(type_is_nullable("Nullable(String)"));
        assert!(type_is_nullable("LowCardinality(Nullable(UInt64))"));
        assert!(type_is_nullable(
            "SimpleAggregateFunction(max, Nullable(DateTime))"
        ));
        assert!(!type_is_nullable("Array(Nullable(String))"));
        assert!(!type_is_nullable("String"));
    }
}
