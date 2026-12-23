//! Clipboard formatting for result-table cells and rows.
//!
//! Unlike [`crate::panels::result_table::display_cell`], which truncates a value to a
//! single-line preview for drawing, these helpers always preserve the complete cell value so a
//! copy never loses data.

use kestrel_core::{CellValue, hex_bytes};

/// Full clipboard text for one cell.
///
/// `NULL` copies as `NULL`, binary values copy as a PostgreSQL-style hex literal, and every other
/// value copies its complete, un-truncated string form (including multi-line text).
pub fn cell_clipboard_text(value: &CellValue) -> String {
    match value {
        CellValue::Null => "NULL".to_string(),
        CellValue::Bytes(bytes) => hex_bytes(bytes),
        _ => value.to_string(),
    }
}

/// Clipboard text for one row, formatted as TSV.
///
/// Cells are separated by tabs, and `NULL` becomes an empty field. A non-null field is quoted with
/// double quotes (and embedded quotes doubled) when it contains a tab, quote, or line break, so
/// spreadsheet applications parse the pasted row back into the same cells.
pub fn row_clipboard_tsv(row: &[CellValue]) -> String {
    let mut out = String::new();
    for (index, value) in row.iter().enumerate() {
        if index > 0 {
            out.push('\t');
        }
        if value.is_null() {
            continue;
        }
        let text = cell_clipboard_text(value);
        push_tsv_field(&mut out, &text);
    }
    out
}

fn push_tsv_field(out: &mut String, text: &str) {
    let needs_quotes = text
        .chars()
        .any(|character| matches!(character, '\t' | '"' | '\n' | '\r'));
    if !needs_quotes {
        out.push_str(text);
        return;
    }
    out.push('"');
    for character in text.chars() {
        if character == '"' {
            out.push('"');
        }
        out.push(character);
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kestrel_core::CellValue;

    use super::{cell_clipboard_text, row_clipboard_tsv};

    #[test]
    fn long_and_multiline_text_copies_in_full() {
        let long = format!("{}\nsecond line", "x".repeat(250));
        let value = CellValue::text(long.clone());
        assert_eq!(cell_clipboard_text(&value), long);

        let multiline = "first\nsecond\r\nthird";
        assert_eq!(cell_clipboard_text(&CellValue::text(multiline)), multiline);
    }

    #[test]
    fn null_copies_as_literal_for_cells_and_empty_for_rows() {
        assert_eq!(cell_clipboard_text(&CellValue::Null), "NULL");
        assert_eq!(row_clipboard_tsv(&[CellValue::Null]), "");
        assert_eq!(
            row_clipboard_tsv(&[CellValue::text("a"), CellValue::Null]),
            "a\t"
        );
        assert_eq!(
            row_clipboard_tsv(&[CellValue::Null, CellValue::Null, CellValue::Null]),
            "\t\t"
        );
    }

    #[test]
    fn bytes_copy_as_hex() {
        let bytes = CellValue::Bytes(Arc::from(&[0x00, 0xAB, 0xFF][..]));
        assert_eq!(cell_clipboard_text(&bytes), "\\x00abff");
    }

    #[test]
    fn scalars_copy_as_their_string_representation() {
        assert_eq!(cell_clipboard_text(&CellValue::Bool(true)), "true");
        assert_eq!(cell_clipboard_text(&CellValue::Int(-42)), "-42");
        assert_eq!(cell_clipboard_text(&CellValue::Float(1.5)), "1.5");
        assert_eq!(cell_clipboard_text(&CellValue::other("custom")), "custom");
    }

    #[test]
    fn rows_quote_tabs_quotes_and_line_breaks() {
        let row = [
            CellValue::text("plain"),
            CellValue::text("has\ttab"),
            CellValue::text("say \"hi\""),
            CellValue::text("line\nbreak"),
            CellValue::text("carriage\rreturn"),
            CellValue::Null,
        ];
        assert_eq!(
            row_clipboard_tsv(&row),
            "plain\t\"has\ttab\"\t\"say \"\"hi\"\"\"\t\"line\nbreak\"\t\"carriage\rreturn\"\t"
        );
    }

    #[test]
    fn empty_and_missing_rows_are_empty() {
        assert_eq!(row_clipboard_tsv(&[]), "");
        assert_eq!(row_clipboard_tsv(&[CellValue::text("")]), "");
    }
}
