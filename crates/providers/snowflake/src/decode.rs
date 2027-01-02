//! Defensive decoding of Snowflake SQL API result sets.

use kestrel_core::{CellValue, ColumnMeta, CoreError, CoreResult};
use serde_json::Value;

/// Decoded columns and rows from one SQL API response page.
pub struct DecodedResult {
    /// Column metadata.
    pub columns: Vec<ColumnMeta>,
    /// Rows, already clipped to the requested limit.
    pub rows: Vec<Vec<CellValue>>,
    /// Whether the response contained more rows than the limit.
    pub truncated: bool,
}

/// Decodes `resultSetMetaData.rowType` and `data` from a SQL API response object.
///
/// Missing data is an empty result; malformed metadata is a query error. Cell decoding is
/// deliberately lossless and never panics: integers outside `i64` and unparseable numbers stay
/// text, and values for unknown Snowflake types are rendered as text.
pub fn decode_result_set(value: &Value, max_rows: usize) -> CoreResult<DecodedResult> {
    let metadata = value.get("resultSetMetaData");
    let row_type = metadata
        .and_then(|metadata| metadata.get("rowType"))
        .and_then(Value::as_array);
    let data = value.get("data").and_then(Value::as_array);

    let Some(row_type) = row_type else {
        if data.is_some_and(|rows| !rows.is_empty()) {
            return Err(CoreError::Query(
                "malformed Snowflake response: data is missing row metadata".to_string(),
            ));
        }
        return Ok(DecodedResult {
            columns: Vec::new(),
            rows: Vec::new(),
            truncated: false,
        });
    };

    let mut columns = Vec::with_capacity(row_type.len());
    for (index, column) in row_type.iter().enumerate() {
        let name = column
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("column_{}", index + 1));
        let type_name = column
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string);
        let nullable = column.get("nullable").and_then(Value::as_bool);
        columns.push(ColumnMeta {
            name,
            type_name,
            nullable,
        });
    }

    let data = data.map(Vec::as_slice).unwrap_or(&[]);
    let mut rows = Vec::with_capacity(data.len().min(max_rows));
    let mut truncated = data.len() > max_rows;
    for row in data.iter().take(max_rows) {
        let Some(cells) = row.as_array() else {
            return Err(CoreError::Query(
                "malformed Snowflake response: a row is not an array".to_string(),
            ));
        };
        let mut decoded = Vec::with_capacity(columns.len());
        for (index, column) in columns.iter().enumerate() {
            decoded.push(match cells.get(index) {
                Some(cell) => decode_cell(cell, column.type_name.as_deref()),
                None => CellValue::Null,
            });
        }
        rows.push(decoded);
    }
    if data.len() > max_rows && max_rows == 0 {
        truncated = true;
    }
    Ok(DecodedResult {
        columns,
        rows,
        truncated,
    })
}

fn decode_cell(value: &Value, type_name: Option<&str>) -> CellValue {
    match value {
        Value::Null => CellValue::Null,
        Value::Bool(value) => CellValue::Bool(*value),
        Value::Number(number) => match normalized_type(type_name).as_str() {
            "fixed" => number
                .as_i64()
                .map(CellValue::Int)
                .unwrap_or_else(|| CellValue::text(number.to_string())),
            "real" => number
                .as_f64()
                .filter(|value| value.is_finite())
                .map(CellValue::Float)
                .unwrap_or_else(|| CellValue::text(number.to_string())),
            _ => CellValue::text(number.to_string()),
        },
        Value::String(text) => decode_text_cell(text, type_name),
        Value::Array(_) | Value::Object(_) => {
            CellValue::other(serde_json::to_string(value).unwrap_or_default())
        }
    }
}

fn decode_text_cell(text: &str, type_name: Option<&str>) -> CellValue {
    match normalized_type(type_name).as_str() {
        "boolean" => match text.to_ascii_lowercase().as_str() {
            "true" | "1" => CellValue::Bool(true),
            "false" | "0" => CellValue::Bool(false),
            _ => CellValue::text(text.to_string()),
        },
        "fixed" => text
            .trim()
            .parse::<i64>()
            .ok()
            .map(CellValue::Int)
            .unwrap_or_else(|| CellValue::text(text.to_string())),
        "real" => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .map(CellValue::Float)
            .unwrap_or_else(|| CellValue::text(text.to_string())),
        _ => CellValue::text(text.to_string()),
    }
}

fn normalized_type(type_name: Option<&str>) -> String {
    let Some(type_name) = type_name else {
        return String::new();
    };
    type_name
        .split_once('(')
        .map_or(type_name, |(base, _)| base)
        .trim()
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_typed_values_and_nulls() {
        let value = json!({
            "resultSetMetaData": {
                "rowType": [
                    { "name": "ID", "type": "fixed", "nullable": false },
                    { "name": "ACTIVE", "type": "boolean" },
                    { "name": "SCORE", "type": "real" },
                    { "name": "META", "type": "variant" },
                    { "name": "NAME", "type": "text" }
                ]
            },
            "data": [
                ["42", "true", "1.5", "{\"a\":1}", null],
                ["not-a-number", "false", "NaN", null, "hello"]
            ]
        });
        let decoded = decode_result_set(&value, 10).unwrap();
        assert_eq!(decoded.columns.len(), 5);
        assert_eq!(decoded.rows[0][0], CellValue::Int(42));
        assert_eq!(decoded.rows[0][1], CellValue::Bool(true));
        assert_eq!(decoded.rows[0][2], CellValue::Float(1.5));
        assert_eq!(decoded.rows[0][3], CellValue::text("{\"a\":1}"));
        assert_eq!(decoded.rows[0][4], CellValue::Null);
        assert_eq!(decoded.rows[1][0], CellValue::text("not-a-number"));
        assert_eq!(decoded.rows[1][2], CellValue::text("NaN"));
    }

    #[test]
    fn truncates_without_panicking_on_short_rows() {
        let value = json!({
            "resultSetMetaData": { "rowType": [{ "name": "A", "type": "text" }] },
            "data": [["one"], ["two"], []]
        });
        let decoded = decode_result_set(&value, 2).unwrap();
        assert_eq!(decoded.rows.len(), 2);
        assert!(decoded.truncated);
        let short = decode_result_set(&value, 3).unwrap();
        assert_eq!(short.rows[2][0], CellValue::Null);
    }

    #[test]
    fn malformed_rows_are_errors() {
        let value = json!({
            "resultSetMetaData": { "rowType": [{ "name": "A", "type": "text" }] },
            "data": ["not a row"]
        });
        assert!(decode_result_set(&value, 5).is_err());
    }
}
