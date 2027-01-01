//! Caret-based SQL execution target resolution.
//!
//! This module is deliberately free of GPUI so the exact statement/subquery
//! selection rules can be unit tested without a window. The editor adapter
//! lives in [`super::sql_panel`].

use std::ops::Range;

use kestrel_core::clickhouse_lex::{ClickHouseSpanKind, scan_clickhouse_span};
use kestrel_core::mysql_lex::{MySqlSpanKind, scan_mysql_span};
use serde::{Deserialize, Serialize};

use super::sql_snippets::SqlDialect;

/// How `Ctrl+Enter` chooses the SQL to execute in a SQL console.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryExecutionMode {
    /// DataGrip default: runs the innermost parenthesized subquery containing the caret,
    /// or the statement containing the caret if not inside a subquery.
    #[default]
    SmallestSubqueryOrStatement,
    /// Runs the full top-level statement containing the caret.
    Statement,
    /// Runs the entire script in the editor.
    WholeScript,
}

impl QueryExecutionMode {
    /// Every mode in menu order.
    pub const ALL: [Self; 3] = [
        Self::SmallestSubqueryOrStatement,
        Self::Statement,
        Self::WholeScript,
    ];

    /// Full menu label.
    pub fn label(&self) -> &'static str {
        match self {
            Self::SmallestSubqueryOrStatement => "Subquery / Statement",
            Self::Statement => "Statement",
            Self::WholeScript => "Whole script",
        }
    }

    /// Compact toolbar label.
    pub fn short_label(&self) -> &'static str {
        match self {
            Self::SmallestSubqueryOrStatement => "At caret",
            Self::Statement => "Statement",
            Self::WholeScript => "Script",
        }
    }
}

/// SQL chosen for execution together with its exact byte range in the editor buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionTarget {
    pub sql: String,
    pub range: Range<usize>,
}

#[derive(Debug, Clone, Copy)]
struct Statement {
    /// Trimmed raw segment including its trailing `;` when present.
    raw_start: usize,
    raw_end: usize,
    /// SQL content with surrounding whitespace, leading comments and a single
    /// trailing `;` removed.
    sql_start: usize,
    sql_end: usize,
}

/// Keywords that begin a new top-level statement after a blank line when the
/// preceding statement was not terminated by `;`.
const STATEMENT_KEYWORDS: &[&str] = &[
    "SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "MERGE", "CREATE", "ALTER", "DROP", "TRUNCATE",
    "EXEC", "EXECUTE", "EXPLAIN", "SHOW", "VALUES", "TABLE", "DECLARE", "SET",
];

/// Leading keywords that make a parenthesized expression a query subquery.
const QUERY_KEYWORDS: &[&str] = &["SELECT", "WITH", "VALUES", "TABLE"];

/// Resolves the SQL that `Ctrl+Enter` should execute for `selection` in `full_sql`.
///
/// A non-empty selection always wins. Otherwise `mode` chooses between the
/// whole script, the statement under the caret, or the innermost query
/// subquery containing the caret.
pub fn resolve_execution_target(
    full_sql: &str,
    selection: Range<usize>,
    mode: QueryExecutionMode,
    dialect: SqlDialect,
) -> Option<ExecutionTarget> {
    if selection.start < selection.end {
        let start = clamp_down(full_sql, selection.start);
        let end = clamp_up(full_sql, selection.end).max(start);
        let (trim_start, trim_end) = trim_ws_bounds(full_sql, start, end);
        if trim_start < trim_end {
            return Some(ExecutionTarget {
                sql: full_sql[trim_start..trim_end].to_string(),
                range: trim_start..trim_end,
            });
        }
    }

    if mode == QueryExecutionMode::WholeScript {
        let (start, end) = trim_ws_bounds(full_sql, 0, full_sql.len());
        if start >= end {
            return None;
        }
        return Some(ExecutionTarget {
            sql: full_sql[start..end].to_string(),
            range: start..end,
        });
    }

    let caret = clamp_down(full_sql, selection.start);
    let statements = split_statements(full_sql, dialect);
    let statement = pick_statement(&statements, caret)?;

    if mode == QueryExecutionMode::SmallestSubqueryOrStatement
        && let Some(target) = innermost_query_subquery(full_sql, statement, caret, dialect)
    {
        return Some(target);
    }

    Some(ExecutionTarget {
        sql: full_sql[statement.sql_start..statement.sql_end].to_string(),
        range: statement.sql_start..statement.sql_end,
    })
}

/// Splits `sql` into executable statements using the same rules as caret-based execution.
///
/// Semicolons, T-SQL `GO` batches and blank-line-separated statements are split while strings,
/// quoted identifiers and comments are respected. Each statement is trimmed with its trailing
/// `;` removed, matching the SQL returned by [`resolve_execution_target`].
pub fn split_execution_statements(sql: &str, dialect: SqlDialect) -> Vec<String> {
    split_statements(sql, dialect)
        .into_iter()
        .map(|statement| sql[statement.sql_start..statement.sql_end].to_string())
        .collect()
}

fn clamp_down(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn clamp_up(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while offset < text.len() && !text.is_char_boundary(offset) {
        offset += 1;
    }
    offset
}

fn trim_ws_bounds(text: &str, start: usize, end: usize) -> (usize, usize) {
    let slice = &text[start..end];
    let trimmed_start = slice.trim_start();
    let leading = slice.len() - trimmed_start.len();
    let trimmed = trimmed_start.trim_end();
    (start + leading, start + leading + trimmed.len())
}

fn trim_ws_end(text: &str, start: usize, end: usize) -> usize {
    let slice = &text[start..end];
    start + slice.trim_end().len()
}

fn starts_with_keyword(text: &str, position: usize, end: usize, keywords: &[&str]) -> bool {
    if position >= end || !text.is_char_boundary(position) || !text.is_char_boundary(end) {
        return false;
    }
    let slice = &text[position..end];
    let bytes = slice.as_bytes();
    keywords.iter().any(|keyword| {
        let keyword = keyword.as_bytes();
        if bytes.len() < keyword.len() || !bytes[..keyword.len()].eq_ignore_ascii_case(keyword) {
            return false;
        }
        match bytes.get(keyword.len()) {
            Some(next) => !(next.is_ascii_alphanumeric() || *next == b'_'),
            None => true,
        }
    })
}

fn skip_line_comment(bytes: &[u8], start: usize, end: usize) -> usize {
    let mut index = start + 2;
    while index < end && bytes[index] != b'\n' {
        index += 1;
    }
    index
}

fn skip_block_comment(bytes: &[u8], start: usize, end: usize) -> usize {
    let mut index = start + 2;
    let mut depth = 1usize;
    while index < end {
        if index + 1 < end && bytes[index] == b'/' && bytes[index + 1] == b'*' {
            depth += 1;
            index += 2;
        } else if index + 1 < end && bytes[index] == b'*' && bytes[index + 1] == b'/' {
            depth -= 1;
            index += 2;
            if depth == 0 {
                return index;
            }
        } else {
            index += 1;
        }
    }
    end
}

fn skip_quoted(bytes: &[u8], start: usize, end: usize, quote: u8) -> usize {
    let mut index = start + 1;
    while index < end {
        if bytes[index] == quote {
            if index + 1 < end && bytes[index + 1] == quote {
                index += 2;
                continue;
            }
            return index + 1;
        }
        index += 1;
    }
    end
}

fn skip_bracket_identifier(bytes: &[u8], start: usize, end: usize) -> usize {
    let mut index = start + 1;
    while index < end {
        if bytes[index] == b']' {
            if index + 1 < end && bytes[index + 1] == b']' {
                index += 2;
                continue;
            }
            return index + 1;
        }
        index += 1;
    }
    end
}

fn skip_dollar_quoted(bytes: &[u8], start: usize, end: usize) -> Option<usize> {
    if start >= end || bytes[start] != b'$' {
        return None;
    }
    let mut tag_end = start + 1;
    if tag_end < end && bytes[tag_end] == b'$' {
        // `$$` empty tag.
    } else {
        if tag_end >= end {
            return None;
        }
        if !(bytes[tag_end].is_ascii_alphabetic() || bytes[tag_end] == b'_') {
            return None;
        }
        tag_end += 1;
        while tag_end < end && (bytes[tag_end].is_ascii_alphanumeric() || bytes[tag_end] == b'_') {
            tag_end += 1;
        }
        if tag_end >= end || bytes[tag_end] != b'$' {
            return None;
        }
    }
    let delimiter_end = tag_end + 1;
    let delimiter = &bytes[start..delimiter_end];
    let mut index = delimiter_end;
    while index + delimiter.len() <= end {
        if &bytes[index..index + delimiter.len()] == delimiter {
            return Some(index + delimiter.len());
        }
        index += 1;
    }
    Some(end)
}

/// Returns the index after a string literal/comment starting at `index`, or
/// `None` when the byte begins ordinary SQL code.
fn skip_non_code(bytes: &[u8], index: usize, end: usize, dialect: SqlDialect) -> Option<usize> {
    if index >= end {
        return None;
    }
    if dialect == SqlDialect::MySql {
        return scan_mysql_span(&bytes[..end], index).map(|span| span.end);
    }
    if dialect == SqlDialect::ClickHouse {
        return scan_clickhouse_span(&bytes[..end], index).map(|span| span.end);
    }
    match bytes[index] {
        b'\'' => Some(skip_quoted(bytes, index, end, b'\'')),
        b'"' => Some(skip_quoted(bytes, index, end, b'"')),
        b'[' if dialect == SqlDialect::TSql => Some(skip_bracket_identifier(bytes, index, end)),
        b'$' if dialect == SqlDialect::Postgres => skip_dollar_quoted(bytes, index, end),
        b'-' if index + 1 < end && bytes[index + 1] == b'-' => {
            Some(skip_line_comment(bytes, index, end))
        }
        b'/' if index + 1 < end && bytes[index + 1] == b'*' => {
            Some(skip_block_comment(bytes, index, end))
        }
        _ => None,
    }
}

/// Skips whitespace and leading comments, returning the first code byte offset.
fn skip_ws_and_comments(bytes: &[u8], start: usize, end: usize, dialect: SqlDialect) -> usize {
    let mut index = start;
    while index < end {
        if bytes[index].is_ascii_whitespace() {
            index += 1;
            continue;
        }
        if dialect == SqlDialect::MySql {
            // Executable comments such as `/*!40101 SET ... */` are statements.
            match scan_mysql_span(&bytes[..end], index) {
                Some(span) if span.kind == MySqlSpanKind::Comment => {
                    index = span.end;
                    continue;
                }
                _ => break,
            }
        }
        if dialect == SqlDialect::ClickHouse {
            match scan_clickhouse_span(&bytes[..end], index) {
                Some(span) if span.kind == ClickHouseSpanKind::Comment => {
                    index = span.end;
                    continue;
                }
                _ => break,
            }
        }
        if index + 1 < end && bytes[index] == b'-' && bytes[index + 1] == b'-' {
            index = skip_line_comment(bytes, index, end);
            continue;
        }
        if index + 1 < end && bytes[index] == b'/' && bytes[index + 1] == b'*' {
            index = skip_block_comment(bytes, index, end);
            continue;
        }
        break;
    }
    index
}

fn push_statement(
    full_sql: &str,
    chunk_start: usize,
    chunk_end: usize,
    dialect: SqlDialect,
    statements: &mut Vec<Statement>,
) {
    if chunk_start >= chunk_end {
        return;
    }
    let (raw_start, raw_end) = trim_ws_bounds(full_sql, chunk_start, chunk_end);
    if raw_start >= raw_end {
        return;
    }
    let bytes = full_sql.as_bytes();
    let mut sql_end = raw_end;
    if bytes[raw_end - 1] == b';' {
        sql_end = trim_ws_end(full_sql, raw_start, raw_end - 1);
    }
    if sql_end <= raw_start {
        return;
    }
    let sql_start = skip_ws_and_comments(bytes, raw_start, sql_end, dialect);
    if sql_start >= sql_end {
        // Comment-only segment.
        return;
    }
    statements.push(Statement {
        raw_start,
        raw_end,
        sql_start,
        sql_end,
    });
}

fn split_statements(full_sql: &str, dialect: SqlDialect) -> Vec<Statement> {
    let bytes = full_sql.as_bytes();
    let len = bytes.len();
    let mut statements = Vec::new();
    let mut chunk_start = 0usize;
    let mut index = 0usize;
    let mut paren_depth = 0usize;

    while index < len {
        if dialect == SqlDialect::TSql
            && paren_depth == 0
            && (index == 0 || bytes[index - 1] == b'\n')
        {
            let line_end = bytes[index..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(len, |offset| index + offset);
            if full_sql[index..line_end].trim().eq_ignore_ascii_case("GO") {
                push_statement(full_sql, chunk_start, index, dialect, &mut statements);
                let next = if line_end < len { line_end + 1 } else { len };
                chunk_start = next;
                index = next;
                continue;
            }
        }

        if let Some(next) = skip_non_code(bytes, index, len, dialect) {
            index = next;
            continue;
        }

        match bytes[index] {
            b'(' => {
                paren_depth += 1;
                index += 1;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                index += 1;
            }
            b';' if paren_depth == 0 => {
                push_statement(full_sql, chunk_start, index + 1, dialect, &mut statements);
                chunk_start = index + 1;
                index += 1;
            }
            b'\n' if paren_depth == 0 => {
                let mut lookahead = index + 1;
                let mut newlines = 1usize;
                while lookahead < len && matches!(bytes[lookahead], b' ' | b'\t' | b'\r' | b'\n') {
                    if bytes[lookahead] == b'\n' {
                        newlines += 1;
                    }
                    lookahead += 1;
                }
                if newlines >= 2
                    && lookahead < len
                    && starts_with_keyword(full_sql, lookahead, len, STATEMENT_KEYWORDS)
                {
                    push_statement(full_sql, chunk_start, index, dialect, &mut statements);
                    chunk_start = lookahead;
                    index = lookahead;
                } else {
                    index += 1;
                }
            }
            _ => index += 1,
        }
    }

    if chunk_start < len {
        push_statement(full_sql, chunk_start, len, dialect, &mut statements);
    }
    statements
}

fn pick_statement(statements: &[Statement], caret: usize) -> Option<Statement> {
    if let Some(statement) = statements
        .iter()
        .find(|statement| statement.raw_start <= caret && caret <= statement.raw_end)
    {
        return Some(*statement);
    }
    if let Some(statement) = statements
        .iter()
        .rev()
        .find(|statement| statement.raw_end <= caret)
    {
        return Some(*statement);
    }
    statements.first().copied()
}

fn innermost_query_subquery(
    full_sql: &str,
    statement: Statement,
    caret: usize,
    dialect: SqlDialect,
) -> Option<ExecutionTarget> {
    let bytes = full_sql.as_bytes();
    let end = statement.sql_end;
    let mut stack = Vec::new();
    let mut pairs = Vec::new();
    let mut index = statement.sql_start;

    while index < end {
        if let Some(next) = skip_non_code(bytes, index, end, dialect) {
            index = next;
            continue;
        }
        match bytes[index] {
            b'(' => {
                stack.push(index);
                index += 1;
            }
            b')' => {
                if let Some(open) = stack.pop() {
                    pairs.push((open, index));
                }
                index += 1;
            }
            _ => index += 1,
        }
    }

    pairs.sort_by_key(|(open, close)| close - open);

    for (open, close) in pairs {
        if open < caret && caret <= close {
            let (trim_start, trim_end) = trim_ws_bounds(full_sql, open + 1, close);
            if trim_start >= trim_end {
                continue;
            }
            let keyword_start = skip_ws_and_comments(bytes, trim_start, trim_end, dialect);
            if starts_with_keyword(full_sql, keyword_start, trim_end, QUERY_KEYWORDS) {
                return Some(ExecutionTarget {
                    sql: full_sql[trim_start..trim_end].to_string(),
                    range: trim_start..trim_end,
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_scripts_split_by_mysql_rules() {
        let split = |sql: &str| split_execution_statements(sql, SqlDialect::MySql);
        assert_eq!(
            split("SELECT 'a\\'; b'; # x; y\nSELECT `;` FROM t; -- done"),
            ["SELECT 'a\\'; b'", "SELECT `;` FROM t"]
        );
        // `--1` is arithmetic and block comments do not nest.
        assert_eq!(split("SELECT 5--1; SELECT 2"), ["SELECT 5--1", "SELECT 2"]);
        assert_eq!(
            split("SELECT /* /* */ 1; SELECT 2"),
            ["SELECT /* /* */ 1", "SELECT 2"]
        );
        // Dump files wrap statements in executable comments.
        assert_eq!(
            split("/* note */ /*!40101 SET NAMES utf8mb4 */;\nSELECT 1;"),
            ["/*!40101 SET NAMES utf8mb4 */", "SELECT 1"]
        );
    }

    #[test]
    fn clickhouse_scripts_split_by_clickhouse_rules() {
        let split = |sql: &str| split_execution_statements(sql, SqlDialect::ClickHouse);
        assert_eq!(
            split("SELECT 'a\\'; b'; # x; y\nSELECT `;` FROM t; -- done"),
            ["SELECT 'a\\'; b'", "SELECT `;` FROM t"]
        );
        assert_eq!(
            split("SELECT \"a;b\" FROM t; SELECT 2"),
            ["SELECT \"a;b\" FROM t", "SELECT 2"]
        );
        assert_eq!(split("SELECT 1;\nSELECT 2;"), ["SELECT 1", "SELECT 2"]);
    }

    fn resolve(
        sql: &str,
        caret: usize,
        mode: QueryExecutionMode,
        dialect: SqlDialect,
    ) -> Option<ExecutionTarget> {
        resolve_execution_target(sql, caret..caret, mode, dialect)
    }

    #[test]
    fn split_execution_statements_handles_semicolons_blank_lines_and_go_batches() {
        assert_eq!(
            split_execution_statements("SELECT * FROM a;\nSELECT * FROM b;", SqlDialect::Postgres),
            vec!["SELECT * FROM a", "SELECT * FROM b"]
        );
        assert_eq!(
            split_execution_statements("SELECT * FROM a\n\nSELECT * FROM b", SqlDialect::Postgres),
            vec!["SELECT * FROM a", "SELECT * FROM b"]
        );
        assert_eq!(
            split_execution_statements(
                "SELECT ';' AS semi;\n-- ;\nSELECT 2;",
                SqlDialect::Postgres
            ),
            vec!["SELECT ';' AS semi", "SELECT 2"]
        );
        assert_eq!(
            split_execution_statements(
                "SELECT 1\nGO\nSELECT 2\n  go  \nSELECT 3",
                SqlDialect::TSql
            ),
            vec!["SELECT 1", "SELECT 2", "SELECT 3"]
        );
        assert!(
            split_execution_statements("  -- only a comment\n", SqlDialect::Postgres).is_empty()
        );
    }

    #[test]
    fn execution_mode_labels_and_serde_names() {
        assert_eq!(
            QueryExecutionMode::SmallestSubqueryOrStatement.label(),
            "Subquery / Statement"
        );
        assert_eq!(QueryExecutionMode::Statement.label(), "Statement");
        assert_eq!(QueryExecutionMode::WholeScript.label(), "Whole script");
        assert_eq!(
            QueryExecutionMode::SmallestSubqueryOrStatement.short_label(),
            "At caret"
        );
        assert_eq!(QueryExecutionMode::Statement.short_label(), "Statement");
        assert_eq!(QueryExecutionMode::WholeScript.short_label(), "Script");
        assert_eq!(
            QueryExecutionMode::default(),
            QueryExecutionMode::SmallestSubqueryOrStatement
        );

        for (mode, name) in [
            (
                QueryExecutionMode::SmallestSubqueryOrStatement,
                "smallest_subquery_or_statement",
            ),
            (QueryExecutionMode::Statement, "statement"),
            (QueryExecutionMode::WholeScript, "whole_script"),
        ] {
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, format!("\"{name}\""));
            let back: QueryExecutionMode = serde_json::from_str(&json).unwrap();
            assert_eq!(back, mode);
        }
    }

    #[test]
    fn semicolon_separated_statements_pick_the_segment_under_the_caret() {
        let sql = "SELECT *\nFROM \"Conversations\";\n\nSELECT *\nFROM \"DataSources\";\n\nSELECT *\nFROM \"DataSourceNotes\";";
        let expected = [
            "SELECT *\nFROM \"Conversations\"",
            "SELECT *\nFROM \"DataSources\"",
            "SELECT *\nFROM \"DataSourceNotes\"",
        ];

        let first = sql.find("Conversations").unwrap();
        assert_eq!(
            resolve(
                sql,
                first,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            expected[0]
        );

        let first_semicolon = sql.find(';').unwrap();
        let before = resolve(
            sql,
            first_semicolon,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(before.sql, expected[0]);
        let after = resolve(
            sql,
            first_semicolon + 1,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(
            after.sql, expected[0],
            "caret right after `;` stays on that statement"
        );

        let blank = first_semicolon + 2;
        assert_eq!(
            resolve(
                sql,
                blank,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            expected[0],
            "caret on the blank line picks the preceding statement"
        );

        let second_start = sql.find("SELECT *\nFROM \"DataSources\"").unwrap();
        assert_eq!(
            resolve(
                sql,
                second_start,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            expected[1]
        );
        let second_mid = sql.find("DataSources").unwrap();
        assert_eq!(
            resolve(
                sql,
                second_mid,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            expected[1]
        );
        let second_semicolon = sql[second_mid..].find(';').unwrap() + second_mid;
        assert_eq!(
            resolve(
                sql,
                second_semicolon + 1,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            expected[1]
        );

        let third = sql.find("DataSourceNotes").unwrap();
        let target = resolve(
            sql,
            third,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, expected[2]);
        assert_eq!(&sql[target.range], expected[2]);

        let end = sql.len();
        assert_eq!(
            resolve(
                sql,
                end,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            expected[2]
        );
    }

    #[test]
    fn caret_before_the_first_statement_picks_the_first_statement() {
        let sql = "\n\nSELECT 1;\nSELECT 2;";
        let target = resolve(
            sql,
            0,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, "SELECT 1");
    }

    #[test]
    fn blank_line_separated_statements_without_semicolons() {
        let sql = "SELECT 1\n\nSELECT 2";
        assert_eq!(
            resolve(
                sql,
                2,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            "SELECT 1"
        );
        let second = sql.find("SELECT 2").unwrap() + 3;
        assert_eq!(
            resolve(
                sql,
                second,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            "SELECT 2"
        );
        assert_eq!(
            resolve(
                sql,
                sql.len(),
                QueryExecutionMode::Statement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            "SELECT 2"
        );
        let blank_line = sql.find("\n\n").unwrap() + 1;
        assert_eq!(
            resolve(
                sql,
                blank_line,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            "SELECT 1"
        );
    }

    #[test]
    fn single_newline_without_blank_line_or_keyword_does_not_split() {
        let sql = "SELECT 1\nUNION ALL\nSELECT 2";
        let target = resolve(
            sql,
            sql.find("SELECT 2").unwrap(),
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, sql);
    }

    #[test]
    fn innermost_query_subquery_inside_where_in_clause() {
        let sql = "SELECT * FROM a WHERE id IN (SELECT id FROM b WHERE x = 1)";
        let inner = sql.find("SELECT id FROM b").unwrap() + 4;
        let target = resolve(
            sql,
            inner,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, "SELECT id FROM b WHERE x = 1");
        assert_eq!(&sql[target.range], target.sql);

        let statement = resolve(
            sql,
            inner,
            QueryExecutionMode::Statement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(statement.sql, sql);

        let outer = sql.find("FROM a").unwrap();
        assert_eq!(
            resolve(
                sql,
                outer,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            sql
        );
    }

    #[test]
    fn innermost_nested_subquery_wins() {
        let sql = "SELECT * FROM a WHERE x IN (SELECT id FROM (SELECT id FROM b) nested)";
        let inner = sql.find("SELECT id FROM b").unwrap();
        let target = resolve(
            sql,
            inner + 2,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, "SELECT id FROM b");

        let middle = sql.find("SELECT id FROM (").unwrap();
        let target = resolve(
            sql,
            middle + 2,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, "SELECT id FROM (SELECT id FROM b) nested");
    }

    #[test]
    fn cte_inner_query_and_outer_statement() {
        let sql = "WITH c AS (SELECT * FROM t) SELECT * FROM c";
        let inner = sql.find("SELECT * FROM t").unwrap() + 3;
        let target = resolve(
            sql,
            inner,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, "SELECT * FROM t");
        assert_eq!(&sql[target.range], "SELECT * FROM t");

        let outer = sql.rfind("SELECT * FROM c").unwrap() + 3;
        let target = resolve(
            sql,
            outer,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, sql);

        let statement = resolve(
            sql,
            inner,
            QueryExecutionMode::Statement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(statement.sql, sql);
    }

    #[test]
    fn non_query_parentheses_are_not_subqueries() {
        let sql = "SELECT * FROM t WHERE id IN (1, 2, 3)";
        let two = sql.find('2').unwrap();
        let target = resolve(
            sql,
            two,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, sql);
    }

    #[test]
    fn non_empty_selection_overrides_every_mode() {
        let sql = "SELECT 1;\nSELECT 2;\nSELECT 3;";
        let start = sql.find("SELECT 2").unwrap();
        let end = start + "SELECT 2".len();
        // Select the statement plus surrounding whitespace; the result trims it.
        let selection_start = start - 1;
        let selection_end = end;
        for mode in QueryExecutionMode::ALL {
            let target = resolve_execution_target(
                sql,
                selection_start..selection_end,
                mode,
                SqlDialect::Postgres,
            )
            .unwrap();
            assert_eq!(target.sql, "SELECT 2");
            assert_eq!(target.range, start..end);

            // Any non-empty selection still wins even when mode is WholeScript.
            let full_selection =
                resolve_execution_target(sql, 0..sql.len(), mode, SqlDialect::Postgres).unwrap();
            assert_eq!(full_selection.sql, sql.trim());
        }
    }

    #[test]
    fn selection_clamps_safely_to_char_boundaries() {
        let sql = "SELECT 'é' AS value";
        let start = sql.find('é').unwrap();
        let target = resolve_execution_target(
            sql,
            start..start + 1,
            QueryExecutionMode::Statement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, "é");
        let out_of_bounds = resolve_execution_target(
            sql,
            sql.len() + 10..sql.len() + 20,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(
            out_of_bounds.sql, sql,
            "an out-of-bounds selection clamps instead of panicking"
        );
    }

    #[test]
    fn whole_script_returns_the_entire_buffer() {
        let sql = "\nSELECT 1;\nSELECT 2;\n";
        let target = resolve(
            sql,
            2,
            QueryExecutionMode::WholeScript,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, "SELECT 1;\nSELECT 2;");
        assert_eq!(target.range, 1..sql.trim_end().len());
        assert!(
            resolve(
                "   \n\t",
                0,
                QueryExecutionMode::WholeScript,
                SqlDialect::Postgres
            )
            .is_none()
        );
    }

    #[test]
    fn semicolons_inside_strings_and_comments_do_not_split() {
        let sql = "SELECT ';' AS semi;\nSELECT 2 -- ;\n;\nSELECT 3;";
        let first = sql.find("';'").unwrap();
        assert_eq!(
            resolve(
                sql,
                first,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            "SELECT ';' AS semi"
        );

        let second = sql.find("SELECT 2").unwrap() + 2;
        assert_eq!(
            resolve(
                sql,
                second,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            "SELECT 2 -- ;"
        );

        let third = sql.find("SELECT 3").unwrap();
        assert_eq!(
            resolve(
                sql,
                third,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres
            )
            .unwrap()
            .sql,
            "SELECT 3"
        );
    }

    #[test]
    fn nested_block_comments_do_not_split_statements() {
        let sql = "SELECT 1 /* outer /* ; */ still ; */ AS x;\nSELECT 2;";
        let first = sql.find("outer").unwrap();
        let target = resolve(
            sql,
            first,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, "SELECT 1 /* outer /* ; */ still ; */ AS x");
        assert_eq!(
            resolve(
                sql,
                sql.find("SELECT 2").unwrap(),
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres,
            )
            .unwrap()
            .sql,
            "SELECT 2"
        );
    }

    #[test]
    fn comment_only_segments_are_ignored_and_leading_comments_trimmed() {
        let sql = "-- header\n\nSELECT 1;\n/* note */ SELECT 2;";
        let first = resolve(
            sql,
            sql.find("SELECT 1").unwrap(),
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(first.sql, "SELECT 1");
        let second = resolve(
            sql,
            sql.find("SELECT 2").unwrap(),
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(second.sql, "SELECT 2");
    }

    #[test]
    fn postgres_dollar_quoted_strings_and_double_quotes_do_not_split() {
        let sql = "SELECT $$a;b$$ AS body, \"x\"\"y;\" FROM t;\nSELECT 2;";
        let first = sql.find("a;b").unwrap();
        let target = resolve(
            sql,
            first,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(target.sql, "SELECT $$a;b$$ AS body, \"x\"\"y;\" FROM t");

        let tagged = "SELECT $tag$ ; $$ ; $tag$ AS body;\nSELECT 2;";
        assert_eq!(
            resolve(
                tagged,
                tagged.find("$$").unwrap(),
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres,
            )
            .unwrap()
            .sql,
            "SELECT $tag$ ; $$ ; $tag$ AS body"
        );
        assert_eq!(
            resolve(
                tagged,
                tagged.find("SELECT 2").unwrap(),
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres,
            )
            .unwrap()
            .sql,
            "SELECT 2"
        );
    }

    #[test]
    fn tsql_bracket_identifiers_and_go_batches() {
        let sql = "SELECT [a;b]]c] FROM t;\nSELECT 2;";
        let target = resolve(
            sql,
            sql.find("a;b").unwrap(),
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::TSql,
        )
        .unwrap();
        assert_eq!(target.sql, "SELECT [a;b]]c] FROM t");

        // In Postgres brackets are not identifier quoting, so `;` splits there.
        let split = resolve(
            "SELECT [a;b] FROM t;\nSELECT 2;",
            5,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(split.sql, "SELECT [a");

        let batches = "SELECT 1\nGO\nSELECT 2\n  go  \nSELECT 3";
        let target = resolve(
            batches,
            batches.find("SELECT 2").unwrap() + 2,
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::TSql,
        )
        .unwrap();
        assert_eq!(target.sql, "SELECT 2");
        let target = resolve(
            batches,
            batches.find("SELECT 3").unwrap(),
            QueryExecutionMode::SmallestSubqueryOrStatement,
            SqlDialect::TSql,
        )
        .unwrap();
        assert_eq!(target.sql, "SELECT 3");
        assert_eq!(
            resolve(
                batches,
                batches.find("SELECT 1").unwrap(),
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::TSql,
            )
            .unwrap()
            .sql,
            "SELECT 1"
        );
    }

    #[test]
    fn strings_and_comments_hide_parentheses_from_subquery_detection() {
        let sql = "SELECT '(SELECT 1)' AS literal WHERE x IN (1) -- (SELECT 2)";
        let inside_literal = sql.find("SELECT 1").unwrap() + 2;
        assert_eq!(
            resolve(
                sql,
                inside_literal,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres,
            )
            .unwrap()
            .sql,
            sql
        );

        let sql = "SELECT /* (SELECT 1) */ * FROM t WHERE x IN (SELECT id FROM t)";
        let in_subquery = sql.find("SELECT id FROM t").unwrap() + 3;
        assert_eq!(
            resolve(
                sql,
                in_subquery,
                QueryExecutionMode::SmallestSubqueryOrStatement,
                SqlDialect::Postgres,
            )
            .unwrap()
            .sql,
            "SELECT id FROM t"
        );
    }
}
