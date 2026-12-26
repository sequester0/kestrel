//! Conversion of text protocol values to [`CellValue`]s.
//!
//! The text protocol returns every value the way the server prints it. Values that would lose
//! precision or formatting as a number stay text.

use kestrel_core::{CellValue, ColumnMeta};
use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::{Column, Row, Value};

/// Character set number of binary strings.
const BINARY_CHARSET: u16 = 63;

/// Describes a result column.
pub fn column_meta(column: &Column) -> ColumnMeta {
    ColumnMeta {
        name: column.name_str().into_owned(),
        type_name: Some(type_name(column)),
        nullable: Some(!column.flags().contains(ColumnFlags::NOT_NULL_FLAG)),
    }
}

/// Decodes a result row.
pub fn decode_row(row: Row) -> Vec<CellValue> {
    let columns = row.columns();
    row.unwrap()
        .into_iter()
        .zip(columns.iter())
        .map(|(value, column)| decode(value, column))
        .collect()
}

/// Decodes one value.
fn decode(value: Value, column: &Column) -> CellValue {
    let bytes = match value {
        Value::NULL => return CellValue::Null,
        Value::Bytes(bytes) => bytes,
        // Only the binary protocol produces typed values.
        other => return CellValue::Other(other.as_sql(true).into()),
    };

    match column.column_type() {
        ColumnType::MYSQL_TYPE_TINY
        | ColumnType::MYSQL_TYPE_SHORT
        | ColumnType::MYSQL_TYPE_INT24
        | ColumnType::MYSQL_TYPE_LONG
        | ColumnType::MYSQL_TYPE_LONGLONG
        | ColumnType::MYSQL_TYPE_YEAR => integer(bytes),
        ColumnType::MYSQL_TYPE_FLOAT | ColumnType::MYSQL_TYPE_DOUBLE => {
            match std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| text.parse().ok())
            {
                Some(value) => CellValue::Float(value),
                None => text(bytes),
            }
        }
        ColumnType::MYSQL_TYPE_BIT => bit(&bytes),
        ColumnType::MYSQL_TYPE_GEOMETRY | ColumnType::MYSQL_TYPE_VECTOR => {
            CellValue::Bytes(bytes.into())
        }
        _ if is_binary_string(column) => CellValue::Bytes(bytes.into()),
        _ => text(bytes),
    }
}

/// Keeps unsigned values above `i64::MAX` and `ZEROFILL` padding as text.
fn integer(bytes: Vec<u8>) -> CellValue {
    match std::str::from_utf8(&bytes).ok().and_then(|text| {
        text.parse::<i64>()
            .ok()
            .filter(|value| value.to_string() == text)
    }) {
        Some(value) => CellValue::Int(value),
        None => text(bytes),
    }
}

/// `BIT` values arrive as up to eight big-endian bytes.
fn bit(bytes: &[u8]) -> CellValue {
    if bytes.len() > 8 {
        return CellValue::Bytes(bytes.into());
    }
    let value = bytes
        .iter()
        .fold(0u64, |value, byte| (value << 8) | u64::from(*byte));
    match i64::try_from(value) {
        Ok(value) => CellValue::Int(value),
        Err(_) => CellValue::Text(value.to_string().into()),
    }
}

fn text(bytes: Vec<u8>) -> CellValue {
    match String::from_utf8(bytes) {
        Ok(text) => CellValue::Text(text.into()),
        Err(err) => CellValue::Bytes(err.into_bytes().into()),
    }
}

/// Whether a column holds raw bytes. Dates and numbers also report the binary character set, so
/// the type has to be checked as well.
fn is_binary_string(column: &Column) -> bool {
    column.character_set() == BINARY_CHARSET && is_string(column.column_type())
}

fn is_string(kind: ColumnType) -> bool {
    matches!(
        kind,
        ColumnType::MYSQL_TYPE_VARCHAR
            | ColumnType::MYSQL_TYPE_VAR_STRING
            | ColumnType::MYSQL_TYPE_STRING
            | ColumnType::MYSQL_TYPE_TINY_BLOB
            | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
            | ColumnType::MYSQL_TYPE_LONG_BLOB
            | ColumnType::MYSQL_TYPE_BLOB
    )
}

/// Returns the SQL name of a column's type.
fn type_name(column: &Column) -> String {
    let flags = column.flags();
    let binary = is_binary_string(column);
    let name = match column.column_type() {
        ColumnType::MYSQL_TYPE_TINY => "TINYINT",
        ColumnType::MYSQL_TYPE_SHORT => "SMALLINT",
        ColumnType::MYSQL_TYPE_INT24 => "MEDIUMINT",
        ColumnType::MYSQL_TYPE_LONG => "INT",
        ColumnType::MYSQL_TYPE_LONGLONG => "BIGINT",
        ColumnType::MYSQL_TYPE_FLOAT => "FLOAT",
        ColumnType::MYSQL_TYPE_DOUBLE => "DOUBLE",
        ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL => "DECIMAL",
        ColumnType::MYSQL_TYPE_BIT => return "BIT".to_string(),
        ColumnType::MYSQL_TYPE_YEAR => return "YEAR".to_string(),
        ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE => "DATE",
        ColumnType::MYSQL_TYPE_TIME | ColumnType::MYSQL_TYPE_TIME2 => "TIME",
        ColumnType::MYSQL_TYPE_DATETIME | ColumnType::MYSQL_TYPE_DATETIME2 => "DATETIME",
        ColumnType::MYSQL_TYPE_TIMESTAMP | ColumnType::MYSQL_TYPE_TIMESTAMP2 => "TIMESTAMP",
        ColumnType::MYSQL_TYPE_JSON => "JSON",
        ColumnType::MYSQL_TYPE_GEOMETRY => "GEOMETRY",
        ColumnType::MYSQL_TYPE_VECTOR => "VECTOR",
        ColumnType::MYSQL_TYPE_NULL => "NULL",
        ColumnType::MYSQL_TYPE_ENUM => "ENUM",
        ColumnType::MYSQL_TYPE_SET => "SET",
        _ if flags.contains(ColumnFlags::ENUM_FLAG) => "ENUM",
        _ if flags.contains(ColumnFlags::SET_FLAG) => "SET",
        ColumnType::MYSQL_TYPE_STRING if binary => "BINARY",
        ColumnType::MYSQL_TYPE_STRING => "CHAR",
        ColumnType::MYSQL_TYPE_VARCHAR | ColumnType::MYSQL_TYPE_VAR_STRING if binary => "VARBINARY",
        ColumnType::MYSQL_TYPE_VARCHAR | ColumnType::MYSQL_TYPE_VAR_STRING => "VARCHAR",
        kind if is_string(kind) && binary => "BLOB",
        kind if is_string(kind) => "TEXT",
        _ => "UNKNOWN",
    };
    if column.column_type().is_numeric_type() && flags.contains(ColumnFlags::UNSIGNED_FLAG) {
        format!("{name} UNSIGNED")
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UTF8MB4: u16 = 45;

    fn column(kind: ColumnType) -> Column {
        Column::new(kind).with_character_set(BINARY_CHARSET)
    }

    fn cell(kind: ColumnType, value: &str) -> CellValue {
        decode(Value::Bytes(value.into()), &column(kind))
    }

    fn text_cell(value: &str) -> CellValue {
        CellValue::Text(value.into())
    }

    #[test]
    fn integers_keep_values_that_do_not_fit() {
        let kind = ColumnType::MYSQL_TYPE_LONGLONG;
        assert_eq!(cell(kind, "-42"), CellValue::Int(-42));
        assert_eq!(cell(kind, "9223372036854775807"), CellValue::Int(i64::MAX));
        assert_eq!(
            cell(kind, "18446744073709551615"),
            text_cell("18446744073709551615")
        );
        // ZEROFILL columns are padded by the server.
        assert_eq!(
            cell(ColumnType::MYSQL_TYPE_LONG, "00042"),
            text_cell("00042")
        );
        assert_eq!(
            cell(ColumnType::MYSQL_TYPE_YEAR, "2026"),
            CellValue::Int(2026)
        );
    }

    #[test]
    fn decimals_dates_and_json_stay_text() {
        for (kind, value) in [
            (ColumnType::MYSQL_TYPE_NEWDECIMAL, "12345678901234567890.10"),
            (ColumnType::MYSQL_TYPE_DATETIME, "0000-00-00 00:00:00"),
            (ColumnType::MYSQL_TYPE_TIME, "-838:59:59"),
            (ColumnType::MYSQL_TYPE_JSON, "{\"a\": 1}"),
        ] {
            assert_eq!(cell(kind, value), text_cell(value));
        }
    }

    #[test]
    fn floats_and_bits_become_numbers() {
        assert_eq!(
            cell(ColumnType::MYSQL_TYPE_DOUBLE, "1.5"),
            CellValue::Float(1.5)
        );
        assert_eq!(bit(&[1]), CellValue::Int(1));
        assert_eq!(bit(&[1, 0]), CellValue::Int(256));
        assert_eq!(bit(&[0xff; 8]), text_cell("18446744073709551615"));
    }

    #[test]
    fn strings_follow_the_character_set() {
        let blob = ColumnType::MYSQL_TYPE_BLOB;
        assert_eq!(
            cell(blob, "abc"),
            CellValue::Bytes(b"abc".as_slice().into())
        );

        let text_column = Column::new(blob).with_character_set(UTF8MB4);
        assert_eq!(
            decode(Value::Bytes("Ayşe".into()), &text_column),
            text_cell("Ayşe")
        );
        assert_eq!(
            decode(Value::Bytes(vec![0xff]), &text_column),
            CellValue::Bytes([0xff].as_slice().into())
        );
        assert_eq!(decode(Value::NULL, &text_column), CellValue::Null);
    }

    #[test]
    fn type_names_match_the_sql_types() {
        let utf8 = |kind| Column::new(kind).with_character_set(UTF8MB4);
        assert_eq!(type_name(&column(ColumnType::MYSQL_TYPE_LONG)), "INT");
        assert_eq!(
            type_name(
                &column(ColumnType::MYSQL_TYPE_LONGLONG).with_flags(ColumnFlags::UNSIGNED_FLAG)
            ),
            "BIGINT UNSIGNED"
        );
        assert_eq!(
            type_name(&column(ColumnType::MYSQL_TYPE_DATETIME)),
            "DATETIME"
        );
        assert_eq!(type_name(&column(ColumnType::MYSQL_TYPE_BLOB)), "BLOB");
        assert_eq!(type_name(&utf8(ColumnType::MYSQL_TYPE_BLOB)), "TEXT");
        assert_eq!(
            type_name(&column(ColumnType::MYSQL_TYPE_VAR_STRING)),
            "VARBINARY"
        );
        assert_eq!(
            type_name(&utf8(ColumnType::MYSQL_TYPE_VAR_STRING)),
            "VARCHAR"
        );
        assert_eq!(
            type_name(&utf8(ColumnType::MYSQL_TYPE_STRING).with_flags(ColumnFlags::ENUM_FLAG)),
            "ENUM"
        );
    }
}
