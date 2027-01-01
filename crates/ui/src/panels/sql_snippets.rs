//! Pure SQL snippet templates, trigger matching and completion candidates.
//!
//! This module is deliberately free of any GPUI dependency: expansion, trigger
//! matching and candidate ranking are plain functions over strings and
//! [`TableRef`] values, so they can be unit tested without a window. The editor
//! adapter lives in [`super::sql_completion`].

use std::collections::HashSet;
use std::ops::Range;

use kestrel_core::{ColumnMeta, ServiceKind, TableRef, quote_clickhouse_ident, quote_mysql_ident};

/// SQL dialect used when quoting identifiers and classifying completion context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SqlDialect {
    /// PostgreSQL identifiers fold to lower case unless they need double quotes.
    #[default]
    Postgres,
    /// Microsoft SQL Server identifiers use bracket quoting when necessary.
    TSql,
    /// MySQL and MariaDB identifiers use backticks when necessary.
    MySql,
    /// ClickHouse identifiers use backticks when necessary.
    ClickHouse,
}

impl SqlDialect {
    /// Dialect for a connection kind.
    pub fn from_service_kind(kind: ServiceKind) -> Self {
        match kind {
            ServiceKind::Mssql => Self::TSql,
            ServiceKind::MySql => Self::MySql,
            ServiceKind::ClickHouse => Self::ClickHouse,
            _ => Self::Postgres,
        }
    }
}

fn is_simple_postgres_identifier(ident: &str) -> bool {
    let mut bytes = ident.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first == b'_') {
        return false;
    }
    bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn is_word_identifier(ident: &str) -> bool {
    let mut bytes = ident.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn quote_double(ident: &str) -> String {
    let mut quoted = String::with_capacity(ident.len() + 2);
    quoted.push('"');
    for character in ident.chars() {
        if character == '"' {
            quoted.push('"');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

fn quote_bracket(ident: &str) -> String {
    let mut quoted = String::with_capacity(ident.len() + 2);
    quoted.push('[');
    for character in ident.chars() {
        if character == ']' {
            quoted.push(']');
        }
        quoted.push(character);
    }
    quoted.push(']');
    quoted
}

/// Quotes one identifier only when the dialect requires it.
///
/// PostgreSQL leaves lower-case ASCII identifiers unquoted so they fold exactly as typed, while
/// PascalCase or otherwise special names are double quoted to preserve their case. T-SQL and MySQL
/// leave ASCII word identifiers unquoted and wrap everything else in brackets or backticks.
pub fn quote_identifier(ident: &str, dialect: SqlDialect) -> String {
    match dialect {
        SqlDialect::Postgres => {
            if is_simple_postgres_identifier(ident) {
                ident.to_string()
            } else {
                quote_double(ident)
            }
        }
        SqlDialect::TSql => {
            if is_word_identifier(ident) {
                ident.to_string()
            } else {
                quote_bracket(ident)
            }
        }
        SqlDialect::MySql => {
            if is_word_identifier(ident) {
                ident.to_string()
            } else {
                quote_mysql_ident(ident)
            }
        }
        SqlDialect::ClickHouse => {
            if is_word_identifier(ident) {
                ident.to_string()
            } else {
                quote_clickhouse_ident(ident)
            }
        }
    }
}

/// Quotes each dot-separated part of a qualified identifier for `dialect`.
pub fn quote_qualified_identifier(qualified: &str, dialect: SqlDialect) -> String {
    qualified
        .split('.')
        .map(|part| quote_identifier(part, dialect))
        .collect::<Vec<_>>()
        .join(".")
}

/// A DataGrip-style template: a short trigger word, its expansion body and a
/// human readable description shown next to the completion label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snippet {
    /// The word typed in the editor that expands.
    pub trigger: &'static str,
    /// The template body; the first `$0` marks the caret position.
    pub body: &'static str,
    /// Description rendered in the completion popup detail line.
    pub description: &'static str,
}

/// Every snippet offered by Tab expansion and the completion popup.
pub const SNIPPETS: &[Snippet] = &[
    Snippet {
        trigger: "sel",
        body: "SELECT * FROM $0",
        description: "Select all rows",
    },
    Snippet {
        trigger: "selw",
        body: "SELECT * FROM $0 WHERE ",
        description: "Select with WHERE",
    },
    Snippet {
        trigger: "selc",
        body: "SELECT COUNT(*) FROM $0",
        description: "Count rows",
    },
    Snippet {
        trigger: "sel1",
        body: "SELECT * FROM $0 LIMIT 100",
        description: "Select top 100 rows",
    },
    Snippet {
        trigger: "seld",
        body: "SELECT DISTINCT $0 FROM ",
        description: "Select distinct",
    },
    Snippet {
        trigger: "ins",
        body: "INSERT INTO $0 () VALUES ()",
        description: "Insert row",
    },
    Snippet {
        trigger: "upd",
        body: "UPDATE $0 SET  WHERE ",
        description: "Update rows",
    },
    Snippet {
        trigger: "del",
        body: "DELETE FROM $0 WHERE ",
        description: "Delete rows",
    },
    Snippet {
        trigger: "lj",
        body: "LEFT JOIN $0 ON ",
        description: "Left join",
    },
    Snippet {
        trigger: "ij",
        body: "INNER JOIN $0 ON ",
        description: "Inner join",
    },
    Snippet {
        trigger: "gb",
        body: "GROUP BY $0",
        description: "Group by",
    },
    Snippet {
        trigger: "ob",
        body: "ORDER BY $0 DESC",
        description: "Order by descending",
    },
    Snippet {
        trigger: "cte",
        body: "WITH $0 AS (\n    SELECT *\n    FROM \n)\nSELECT * FROM ",
        description: "Common Table Expression",
    },
    Snippet {
        trigger: "exp",
        body: "EXPLAIN ANALYZE $0",
        description: "Explain analyze",
    },
    Snippet {
        trigger: "ct",
        body: "CREATE TABLE $0 (\n    id BIGSERIAL PRIMARY KEY\n);",
        description: "Create table",
    },
];

/// The result of expanding a snippet body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expansion {
    /// The expanded text, with the caret marker removed.
    pub text: String,
    /// Byte offset of the `$0` marker inside [`Self::text`].
    pub caret: usize,
}

/// A snippet trigger found immediately before the caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnippetMatch {
    /// Byte range of the trigger word inside the line prefix.
    pub range: Range<usize>,
    /// The text to insert in its place, with every `$0` marker removed.
    pub text: String,
    /// Byte offset of the `$0` marker relative to the start of [`Self::text`].
    pub caret: usize,
}

/// Looks a snippet up by trigger, ignoring ASCII case.
pub fn find(trigger: &str) -> Option<&'static Snippet> {
    SNIPPETS
        .iter()
        .find(|snippet| snippet.trigger.eq_ignore_ascii_case(trigger))
}

/// Expands `body`, stripping every `$0` and remembering the first one as the caret.
///
/// Every line after the first is prefixed with `indent`, so a multiline
/// template expanded in an indented block keeps its alignment and the caret
/// stays on the same logical position.
pub fn expand(body: &str, indent: &str) -> Expansion {
    let mut text = String::with_capacity(body.len() + indent.len() * 4);
    let mut caret = None;

    for (index, line) in body.split('\n').enumerate() {
        if index > 0 {
            text.push('\n');
            text.push_str(indent);
        }

        let mut rest = line;
        while let Some(position) = rest.find("$0") {
            text.push_str(&rest[..position]);
            if caret.is_none() {
                caret = Some(text.len());
            }
            rest = &rest[position + "$0".len()..];
        }
        text.push_str(rest);
    }

    Expansion {
        caret: caret.unwrap_or(text.len()),
        text,
    }
}

/// Byte length of the trailing `[A-Za-z0-9_]` run of `line_prefix`.
pub fn word_suffix_len(line_prefix: &str) -> usize {
    line_prefix
        .bytes()
        .rev()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        .count()
}

/// The text between the start of the caret's line and the caret.
///
/// Callers pass everything from the start of the buffer to the caret: snippet
/// ranges are reported relative to this line, but a string or a block comment
/// may have been opened on an earlier line.
pub fn line_prefix(text_before_caret: &str) -> &str {
    match text_before_caret.rfind('\n') {
        Some(index) => &text_before_caret[index + 1..],
        None => text_before_caret,
    }
}

/// Whether the caret sits inside a string literal, a quoted identifier or a comment.
///
/// `text_before_caret` is everything from the start of the buffer to the caret,
/// so a `'…'` string or a `/* …` block comment left open on an earlier line is
/// detected as well. Single-quoted literals and double-quoted identifiers may
/// escape a quote by doubling it (`'it''s'`); a backslash escape is tolerated
/// as well. `--` starts a comment that runs to the end of its line and
/// `/* … */` nests, so a block comment left open at the caret suppresses
/// completion.
pub fn in_string_or_comment(text_before_caret: &str) -> bool {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Code,
        SingleQuote,
        DoubleQuote,
        LineComment,
    }

    let bytes = text_before_caret.as_bytes();
    let mut state = State::Code;
    let mut block_depth = 0usize;
    let mut index = 0;

    while index < bytes.len() {
        let byte = bytes[index];
        match state {
            State::Code => {
                if block_depth > 0 {
                    if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
                        block_depth += 1;
                        index += 2;
                    } else if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                        block_depth -= 1;
                        index += 2;
                    } else {
                        index += 1;
                    }
                } else if byte == b'\'' {
                    state = State::SingleQuote;
                    index += 1;
                } else if byte == b'"' {
                    state = State::DoubleQuote;
                    index += 1;
                } else if byte == b'-' && bytes.get(index + 1) == Some(&b'-') {
                    state = State::LineComment;
                    index += 2;
                } else if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
                    block_depth = 1;
                    index += 2;
                } else {
                    index += 1;
                }
            }
            State::SingleQuote | State::DoubleQuote => {
                let quote = if state == State::SingleQuote {
                    b'\''
                } else {
                    b'"'
                };
                if byte == b'\\' {
                    index += 2;
                } else if byte == quote {
                    if bytes.get(index + 1) == Some(&quote) {
                        index += 2;
                    } else {
                        state = State::Code;
                        index += 1;
                    }
                } else {
                    index += 1;
                }
            }
            State::LineComment => match bytes[index..]
                .iter()
                .position(|byte| *byte == b'\n' || *byte == b'\r')
            {
                Some(position) => {
                    state = State::Code;
                    index += position + 1;
                }
                None => index = bytes.len(),
            },
        }
    }

    state != State::Code || block_depth > 0
}

/// The identifier quote delimiter left open at the caret, if any.
///
/// Double quotes delimit identifiers in PostgreSQL, T-SQL and ClickHouse, brackets in T-SQL and
/// backticks in MySQL (where double quotes delimit strings) and ClickHouse.
/// Returns `None` while the caret is inside a string literal or a comment, so callers can still
/// suppress completion there while allowing `"Con` and `[OBOP` identifier prefixes.
pub fn open_identifier_quote(text_before_caret: &str, dialect: SqlDialect) -> Option<char> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Code,
        SingleQuote,
        DoubleQuote,
        Bracket,
        Backtick,
        LineComment,
        BlockComment,
    }

    let bytes = text_before_caret.as_bytes();
    let mut state = State::Code;
    let mut block_depth = 0usize;
    let mut index = 0usize;

    while index < bytes.len() {
        let byte = bytes[index];
        match state {
            State::Code => {
                if byte == b'\'' {
                    state = State::SingleQuote;
                    index += 1;
                } else if byte == b'"' {
                    state = State::DoubleQuote;
                    index += 1;
                } else if byte == b'[' && dialect == SqlDialect::TSql {
                    state = State::Bracket;
                    index += 1;
                } else if byte == b'`'
                    && matches!(dialect, SqlDialect::MySql | SqlDialect::ClickHouse)
                {
                    state = State::Backtick;
                    index += 1;
                } else if byte == b'-' && bytes.get(index + 1) == Some(&b'-') {
                    state = State::LineComment;
                    index += 2;
                } else if byte == b'#' && dialect == SqlDialect::ClickHouse {
                    state = State::LineComment;
                    index += 1;
                } else if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
                    state = State::BlockComment;
                    block_depth = 1;
                    index += 2;
                } else {
                    index += 1;
                }
            }
            State::SingleQuote => {
                if byte == b'\\' {
                    index = (index + 2).min(bytes.len());
                } else if byte == b'\'' {
                    if bytes.get(index + 1) == Some(&b'\'') {
                        index += 2;
                    } else {
                        state = State::Code;
                        index += 1;
                    }
                } else {
                    index += 1;
                }
            }
            State::DoubleQuote => {
                if byte == b'\\' {
                    index = (index + 2).min(bytes.len());
                } else if byte == b'"' {
                    if bytes.get(index + 1) == Some(&b'"') {
                        index += 2;
                    } else {
                        state = State::Code;
                        index += 1;
                    }
                } else {
                    index += 1;
                }
            }
            State::Bracket | State::Backtick => {
                let close = if state == State::Bracket { b']' } else { b'`' };
                if byte == close {
                    if bytes.get(index + 1) == Some(&close) {
                        index += 2;
                    } else {
                        state = State::Code;
                        index += 1;
                    }
                } else {
                    index += 1;
                }
            }
            State::LineComment => match bytes[index..]
                .iter()
                .position(|byte| *byte == b'\n' || *byte == b'\r')
            {
                Some(position) => {
                    state = State::Code;
                    index += position + 1;
                }
                None => index = bytes.len(),
            },
            State::BlockComment => {
                if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
                    block_depth += 1;
                    index += 2;
                } else if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    block_depth -= 1;
                    index += 2;
                    if block_depth == 0 {
                        state = State::Code;
                    }
                } else {
                    index += 1;
                }
            }
        }
    }

    match state {
        State::DoubleQuote if dialect != SqlDialect::MySql => Some('"'),
        State::Bracket => Some('['),
        State::Backtick => Some('`'),
        _ => None,
    }
}

/// `true` when a snippet may start right after `before`.
///
/// Requiring whitespace or a delimiter (instead of any non-identifier
/// character) also keeps dotted names such as `t.sel` from expanding.
fn starts_a_word(before: Option<char>) -> bool {
    match before {
        None => true,
        Some(character) => character.is_whitespace() || matches!(character, '(' | ',' | ';'),
    }
}

/// Finds the snippet trigger ending at the caret, if any.
///
/// `text_before_caret` is everything from the start of the buffer to the caret;
/// the returned range is relative to the caret's line. The whole trailing word
/// must be an exact trigger (`sele` never matches `sel`) and it must not sit
/// inside a string, a quoted identifier or a comment. Multiline templates
/// inherit the leading indentation of the line the trigger was typed on.
pub fn match_trigger(text_before_caret: &str) -> Option<SnippetMatch> {
    if in_string_or_comment(text_before_caret) {
        return None;
    }

    let line = line_prefix(text_before_caret);
    let trigger_len = word_suffix_len(line);
    if trigger_len == 0 {
        return None;
    }

    let start = line.len() - trigger_len;
    let snippet = find(&line[start..])?;
    if !starts_a_word(line[..start].chars().next_back()) {
        return None;
    }

    let indent: String = line
        .chars()
        .take_while(|character| matches!(character, ' ' | '\t'))
        .collect();
    let expansion = expand(snippet.body, &indent);

    Some(SnippetMatch {
        range: start..line.len(),
        text: expansion.text,
        caret: expansion.caret,
    })
}

/// The SQL keyword immediately before the word under the caret, uppercased.
pub fn previous_keyword(line_prefix: &str) -> Option<String> {
    let word_len = word_suffix_len(line_prefix);
    let before = &line_prefix[..line_prefix.len() - word_len];
    before
        .split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        .rfind(|word| !word.is_empty())
        .map(str::to_ascii_uppercase)
}

/// What a [`Candidate`] represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateKind {
    /// A snippet template.
    Snippet,
    /// A table or view of the connected database.
    Table,
    /// A SQL keyword.
    Keyword,
    /// A column of a table referenced by the current statement.
    Column,
    /// A built-in SQL function of the active dialect.
    Function,
}

/// One row of the completion popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Text shown in the popup.
    pub label: String,
    /// Secondary text shown next to the label.
    pub detail: String,
    /// Text inserted when the candidate is accepted.
    pub insert_text: String,
    /// Byte offset of the caret inside `insert_text`.
    pub caret: usize,
    /// What the candidate represents.
    pub kind: CandidateKind,
}

/// SQL keywords offered by the completion popup.
pub const KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "JOIN",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "FULL",
    "CROSS",
    "ON",
    "USING",
    "GROUP BY",
    "ORDER BY",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "DISTINCT",
    "AS",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "INSERT INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE FROM",
    "RETURNING",
    "WITH",
    "UNION",
    "UNION ALL",
    "EXCEPT",
    "INTERSECT",
    "CREATE TABLE",
    "ALTER TABLE",
    "DROP TABLE",
    "CREATE INDEX",
    "CREATE VIEW",
    "EXPLAIN",
    "EXPLAIN ANALYZE",
    "CURRENT_TIMESTAMP",
    "CURRENT_DATE",
    "CURRENT_USER",
    "ASC",
    "DESC",
    "LIKE",
    "ILIKE",
    "IN",
    "EXISTS",
    "BETWEEN",
    "IS",
    "TRUE",
    "FALSE",
    "PRIMARY KEY",
    "FOREIGN KEY",
    "REFERENCES",
    "DEFAULT",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
];

/// Which SQL dialect offers a built-in function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FunctionDialectScope {
    /// Offered by every dialect.
    Common,
    /// SQL Server / T-SQL only.
    TSql,
    /// PostgreSQL only.
    Postgres,
    /// MySQL and MariaDB only.
    MySql,
}

impl FunctionDialectScope {
    /// Whether this scope is available in `dialect`.
    fn matches(self, dialect: SqlDialect) -> bool {
        matches!(
            (self, dialect),
            (Self::Common, _)
                | (Self::TSql, SqlDialect::TSql)
                | (Self::Postgres, SqlDialect::Postgres)
                | (Self::MySql, SqlDialect::MySql)
        )
    }

    /// Label appended to the function signature in the completion detail line.
    fn label(self) -> &'static str {
        match self {
            Self::Common => "function",
            Self::TSql => "T-SQL",
            Self::Postgres => "Postgres",
            Self::MySql => "MySQL",
        }
    }
}

/// One built-in SQL function offered by the completion popup.
struct BuiltinFunction {
    /// Function name without the argument parentheses.
    name: &'static str,
    /// Whether the caret belongs inside `()` when the candidate is accepted.
    has_args: bool,
    /// Signature or hint shown in the completion detail line.
    signature_detail: &'static str,
    /// Dialects that provide the function.
    dialect_scope: FunctionDialectScope,
}

const fn common_function(
    name: &'static str,
    has_args: bool,
    signature_detail: &'static str,
) -> BuiltinFunction {
    BuiltinFunction {
        name,
        has_args,
        signature_detail,
        dialect_scope: FunctionDialectScope::Common,
    }
}

const fn tsql_function(
    name: &'static str,
    has_args: bool,
    signature_detail: &'static str,
) -> BuiltinFunction {
    BuiltinFunction {
        name,
        has_args,
        signature_detail,
        dialect_scope: FunctionDialectScope::TSql,
    }
}

const fn postgres_function(
    name: &'static str,
    has_args: bool,
    signature_detail: &'static str,
) -> BuiltinFunction {
    BuiltinFunction {
        name,
        has_args,
        signature_detail,
        dialect_scope: FunctionDialectScope::Postgres,
    }
}

const fn mysql_function(
    name: &'static str,
    has_args: bool,
    signature_detail: &'static str,
) -> BuiltinFunction {
    BuiltinFunction {
        name,
        has_args,
        signature_detail,
        dialect_scope: FunctionDialectScope::MySql,
    }
}

/// Built-in SQL functions offered by the completion popup, grouped by dialect scope.
const BUILTIN_FUNCTIONS: &[BuiltinFunction] = &[
    // Common
    common_function("COUNT", true, "COUNT(expr)"),
    common_function("SUM", true, "SUM(expr)"),
    common_function("AVG", true, "AVG(expr)"),
    common_function("MIN", true, "MIN(expr)"),
    common_function("MAX", true, "MAX(expr)"),
    common_function("COALESCE", true, "COALESCE(expr, ...)"),
    common_function("NULLIF", true, "NULLIF(expr1, expr2)"),
    common_function("CAST", true, "CAST(expr AS type)"),
    common_function("LOWER", true, "LOWER(string)"),
    common_function("UPPER", true, "UPPER(string)"),
    common_function("TRIM", true, "TRIM(string)"),
    common_function("LTRIM", true, "LTRIM(string)"),
    common_function("RTRIM", true, "RTRIM(string)"),
    common_function("SUBSTRING", true, "SUBSTRING(string, start, length)"),
    common_function("REPLACE", true, "REPLACE(string, from, to)"),
    common_function("CONCAT", true, "CONCAT(str1, str2, ...)"),
    common_function("LEFT", true, "LEFT(string, length)"),
    common_function("RIGHT", true, "RIGHT(string, length)"),
    common_function("ABS", true, "ABS(number)"),
    common_function("ROUND", true, "ROUND(number, decimals)"),
    common_function("FLOOR", true, "FLOOR(number)"),
    common_function("CEILING", true, "CEILING(number)"),
    common_function("ROW_NUMBER", false, "ROW_NUMBER()"),
    common_function("RANK", false, "RANK()"),
    common_function("DENSE_RANK", false, "DENSE_RANK()"),
    common_function("LAG", true, "LAG(expr, offset, default)"),
    common_function("LEAD", true, "LEAD(expr, offset, default)"),
    common_function("FIRST_VALUE", true, "FIRST_VALUE(expr)"),
    common_function("LAST_VALUE", true, "LAST_VALUE(expr)"),
    // MSSQL / T-SQL
    tsql_function("STRING_AGG", true, "STRING_AGG(expr, separator)"),
    tsql_function("GETDATE", false, "GETDATE()"),
    tsql_function("GETUTCDATE", false, "GETUTCDATE()"),
    tsql_function("SYSDATETIME", false, "SYSDATETIME()"),
    tsql_function("SYSUTCDATETIME", false, "SYSUTCDATETIME()"),
    tsql_function("SYSDATETIMEOFFSET", false, "SYSDATETIMEOFFSET()"),
    tsql_function("DATEADD", true, "DATEADD(part, number, date)"),
    tsql_function("DATEDIFF", true, "DATEDIFF(part, start, end)"),
    tsql_function("DATENAME", true, "DATENAME(part, date)"),
    tsql_function("DATEPART", true, "DATEPART(part, date)"),
    tsql_function("EOMONTH", true, "EOMONTH(date, month_offset)"),
    tsql_function("SWITCHOFFSET", true, "SWITCHOFFSET(date, offset)"),
    tsql_function("TODATETIMEOFFSET", true, "TODATETIMEOFFSET(date, offset)"),
    tsql_function("ISNULL", true, "ISNULL(expr, replacement)"),
    tsql_function("IIF", true, "IIF(condition, true_value, false_value)"),
    tsql_function("CHOOSE", true, "CHOOSE(index, value1, ...)"),
    tsql_function("CONVERT", true, "CONVERT(type, expr, style)"),
    tsql_function("TRY_CAST", true, "TRY_CAST(expr AS type)"),
    tsql_function("TRY_CONVERT", true, "TRY_CONVERT(type, expr, style)"),
    tsql_function("TRY_PARSE", true, "TRY_PARSE(expr AS type)"),
    tsql_function("FORMAT", true, "FORMAT(value, format)"),
    tsql_function("LEN", true, "LEN(string)"),
    tsql_function("DATALENGTH", true, "DATALENGTH(expr)"),
    tsql_function("CHARINDEX", true, "CHARINDEX(substring, string, start)"),
    tsql_function("PATINDEX", true, "PATINDEX(pattern, string)"),
    tsql_function("STUFF", true, "STUFF(string, start, length, replacement)"),
    tsql_function("STRING_SPLIT", true, "STRING_SPLIT(string, separator)"),
    tsql_function("REPLICATE", true, "REPLICATE(string, count)"),
    tsql_function("REVERSE", true, "REVERSE(string)"),
    tsql_function("NEWID", false, "NEWID()"),
    tsql_function("SCOPE_IDENTITY", false, "SCOPE_IDENTITY()"),
    tsql_function("IDENT_CURRENT", true, "IDENT_CURRENT(table)"),
    tsql_function("OBJECT_ID", true, "OBJECT_ID(name)"),
    tsql_function("OBJECT_NAME", true, "OBJECT_NAME(object_id)"),
    tsql_function("DB_NAME", true, "DB_NAME(database_id)"),
    tsql_function("JSON_VALUE", true, "JSON_VALUE(expr, path)"),
    tsql_function("JSON_QUERY", true, "JSON_QUERY(expr, path)"),
    tsql_function("JSON_MODIFY", true, "JSON_MODIFY(expr, path, value)"),
    tsql_function("OPENJSON", true, "OPENJSON(json_expr, path)"),
    tsql_function("ISJSON", true, "ISJSON(expr)"),
    tsql_function("ISNUMERIC", true, "ISNUMERIC(expr)"),
    tsql_function("ISDATE", true, "ISDATE(expr)"),
    tsql_function("POWER", true, "POWER(base, exponent)"),
    tsql_function("SQRT", true, "SQRT(number)"),
    // PostgreSQL
    postgres_function("STRING_AGG", true, "STRING_AGG(expr, separator)"),
    postgres_function("NOW", false, "NOW()"),
    postgres_function("CLOCK_TIMESTAMP", false, "CLOCK_TIMESTAMP()"),
    postgres_function("STATEMENT_TIMESTAMP", false, "STATEMENT_TIMESTAMP()"),
    postgres_function("DATE_TRUNC", true, "DATE_TRUNC(field, source)"),
    postgres_function("DATE_PART", true, "DATE_PART(field, source)"),
    postgres_function("EXTRACT", true, "EXTRACT(field FROM source)"),
    postgres_function("AGE", true, "AGE(timestamp1, timestamp2)"),
    postgres_function("TO_CHAR", true, "TO_CHAR(value, format)"),
    postgres_function("TO_DATE", true, "TO_DATE(text, format)"),
    postgres_function("TO_TIMESTAMP", true, "TO_TIMESTAMP(text, format)"),
    postgres_function("TO_NUMBER", true, "TO_NUMBER(text, format)"),
    postgres_function("GREATEST", true, "GREATEST(expr, ...)"),
    postgres_function("LEAST", true, "LEAST(expr, ...)"),
    postgres_function("CONCAT_WS", true, "CONCAT_WS(separator, str1, ...)"),
    postgres_function("LENGTH", true, "LENGTH(string)"),
    postgres_function("CHAR_LENGTH", true, "CHAR_LENGTH(string)"),
    postgres_function("POSITION", true, "POSITION(substring IN string)"),
    postgres_function("SPLIT_PART", true, "SPLIT_PART(string, delimiter, field)"),
    postgres_function(
        "REGEXP_REPLACE",
        true,
        "REGEXP_REPLACE(string, pattern, replacement)",
    ),
    postgres_function("REGEXP_MATCH", true, "REGEXP_MATCH(string, pattern)"),
    postgres_function("REGEXP_MATCHES", true, "REGEXP_MATCHES(string, pattern)"),
    postgres_function("INITCAP", true, "INITCAP(string)"),
    postgres_function("LPAD", true, "LPAD(string, length, fill)"),
    postgres_function("RPAD", true, "RPAD(string, length, fill)"),
    postgres_function("MD5", true, "MD5(string)"),
    postgres_function("ARRAY_AGG", true, "ARRAY_AGG(expr)"),
    postgres_function("ARRAY_LENGTH", true, "ARRAY_LENGTH(array, dimension)"),
    postgres_function("UNNEST", true, "UNNEST(array)"),
    postgres_function(
        "GENERATE_SERIES",
        true,
        "GENERATE_SERIES(start, stop, step)",
    ),
    postgres_function("GEN_RANDOM_UUID", false, "GEN_RANDOM_UUID()"),
    postgres_function("JSON_AGG", true, "JSON_AGG(expr)"),
    postgres_function("JSONB_AGG", true, "JSONB_AGG(expr)"),
    postgres_function(
        "JSON_BUILD_OBJECT",
        true,
        "JSON_BUILD_OBJECT(key, value, ...)",
    ),
    postgres_function(
        "JSONB_BUILD_OBJECT",
        true,
        "JSONB_BUILD_OBJECT(key, value, ...)",
    ),
    postgres_function(
        "JSONB_EXTRACT_PATH_TEXT",
        true,
        "JSONB_EXTRACT_PATH_TEXT(json, path, ...)",
    ),
    postgres_function("JSONB_ARRAY_ELEMENTS", true, "JSONB_ARRAY_ELEMENTS(jsonb)"),
    postgres_function("JSONB_SET", true, "JSONB_SET(target, path, new_value)"),
    postgres_function("CEIL", true, "CEIL(number)"),
    postgres_function("TRUNC", true, "TRUNC(number, decimals)"),
    postgres_function("POWER", true, "POWER(base, exponent)"),
    postgres_function("SQRT", true, "SQRT(number)"),
    postgres_function("PG_SIZE_PRETTY", true, "PG_SIZE_PRETTY(bytes)"),
    postgres_function(
        "PG_TOTAL_RELATION_SIZE",
        true,
        "PG_TOTAL_RELATION_SIZE(relation)",
    ),
    // MySQL and MariaDB
    mysql_function("NOW", false, "NOW()"),
    mysql_function("CURDATE", false, "CURDATE()"),
    mysql_function("UTC_TIMESTAMP", false, "UTC_TIMESTAMP()"),
    mysql_function("DATE", true, "DATE(expr)"),
    mysql_function("DATE_ADD", true, "DATE_ADD(date, INTERVAL value unit)"),
    mysql_function("DATE_SUB", true, "DATE_SUB(date, INTERVAL value unit)"),
    mysql_function("DATEDIFF", true, "DATEDIFF(date1, date2)"),
    mysql_function("TIMESTAMPDIFF", true, "TIMESTAMPDIFF(unit, start, end)"),
    mysql_function("DATE_FORMAT", true, "DATE_FORMAT(date, format)"),
    mysql_function("STR_TO_DATE", true, "STR_TO_DATE(string, format)"),
    mysql_function("UNIX_TIMESTAMP", true, "UNIX_TIMESTAMP(date)"),
    mysql_function("FROM_UNIXTIME", true, "FROM_UNIXTIME(seconds, format)"),
    mysql_function("EXTRACT", true, "EXTRACT(unit FROM date)"),
    mysql_function("IF", true, "IF(condition, true_value, false_value)"),
    mysql_function("IFNULL", true, "IFNULL(expr, replacement)"),
    mysql_function("CONVERT", true, "CONVERT(expr, type)"),
    mysql_function("GREATEST", true, "GREATEST(expr, ...)"),
    mysql_function("LEAST", true, "LEAST(expr, ...)"),
    mysql_function(
        "GROUP_CONCAT",
        true,
        "GROUP_CONCAT(expr SEPARATOR separator)",
    ),
    mysql_function("CONCAT_WS", true, "CONCAT_WS(separator, str1, ...)"),
    mysql_function("LENGTH", true, "LENGTH(string)"),
    mysql_function("CHAR_LENGTH", true, "CHAR_LENGTH(string)"),
    mysql_function("LOCATE", true, "LOCATE(substring, string, start)"),
    mysql_function("INSTR", true, "INSTR(string, substring)"),
    mysql_function(
        "SUBSTRING_INDEX",
        true,
        "SUBSTRING_INDEX(string, delimiter, count)",
    ),
    mysql_function("LPAD", true, "LPAD(string, length, fill)"),
    mysql_function("RPAD", true, "RPAD(string, length, fill)"),
    mysql_function(
        "REGEXP_REPLACE",
        true,
        "REGEXP_REPLACE(string, pattern, replacement)",
    ),
    mysql_function("FIND_IN_SET", true, "FIND_IN_SET(string, list)"),
    mysql_function("JSON_EXTRACT", true, "JSON_EXTRACT(json, path, ...)"),
    mysql_function("JSON_UNQUOTE", true, "JSON_UNQUOTE(json)"),
    mysql_function("JSON_OBJECT", true, "JSON_OBJECT(key, value, ...)"),
    mysql_function("JSON_ARRAYAGG", true, "JSON_ARRAYAGG(expr)"),
    mysql_function("LAST_INSERT_ID", false, "LAST_INSERT_ID()"),
    mysql_function("ROW_COUNT", false, "ROW_COUNT()"),
    mysql_function("DATABASE", false, "DATABASE()"),
    mysql_function("UUID", false, "UUID()"),
    mysql_function("CEIL", true, "CEIL(number)"),
    mysql_function("TRUNCATE", true, "TRUNCATE(number, decimals)"),
    mysql_function("POWER", true, "POWER(base, exponent)"),
    mysql_function("SQRT", true, "SQRT(number)"),
];

/// Largest number of candidates a single completion request returns.
const MAX_CANDIDATES: usize = 40;

/// Sorts candidates alphabetically, ignoring case.
fn sorted(mut candidates: Vec<Candidate>) -> Vec<Candidate> {
    candidates.sort_by_key(|candidate| candidate.label.to_ascii_lowercase());
    candidates
}

/// Builds the candidate for one snippet, indenting continuation lines by `indent`.
fn snippet_candidate(snippet: &Snippet, indent: &str) -> Candidate {
    let expansion = expand(snippet.body, indent);
    let first_line = expansion.text.lines().next().unwrap_or_default().trim_end();

    Candidate {
        label: snippet.trigger.to_string(),
        detail: format!("{first_line} · {}", snippet.description),
        insert_text: expansion.text,
        caret: expansion.caret,
        kind: CandidateKind::Snippet,
    }
}

/// How an identifier opened by the user around the typed prefix is quoted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteStyle {
    Double,
    Bracket,
    Backtick,
}

/// The delimiter already typed before the completion word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OpenQuote {
    style: QuoteStyle,
    closing_follows: bool,
}

impl OpenQuote {
    fn from_delimiter(delimiter: char, closing_follows: bool) -> Self {
        Self {
            style: match delimiter {
                '[' => QuoteStyle::Bracket,
                '`' => QuoteStyle::Backtick,
                _ => QuoteStyle::Double,
            },
            closing_follows,
        }
    }
}

/// Quotes `ident` for insertion, accounting for an opening delimiter already in the editor.
///
/// The popup edit replaces only the typed word after an opening quote, so the opener is removed
/// from the insertion text and the closing delimiter is kept unless it already follows the caret.
fn insert_identifier(ident: &str, dialect: SqlDialect, open_quote: Option<OpenQuote>) -> String {
    let Some(open) = open_quote else {
        return quote_identifier(ident, dialect);
    };

    let quoted = match open.style {
        QuoteStyle::Double => quote_double(ident),
        QuoteStyle::Bracket => quote_bracket(ident),
        QuoteStyle::Backtick => quote_mysql_ident(ident),
    };
    let mut text = quoted[1..].to_string();
    if open.closing_follows {
        text.pop();
    }
    text
}

/// Builds the candidate for one table.
///
/// Unless a schema was typed already, the label is qualified when the schema is
/// not `public`. A table picked after `auth.` must insert its bare name, so the
/// qualifier the user typed is not repeated.
fn table_candidate(
    table: &TableRef,
    qualified: bool,
    dialect: SqlDialect,
    open_quote: Option<OpenQuote>,
) -> Candidate {
    let schema = table.schema.as_deref();
    let include_schema = qualified
        && schema
            .is_some_and(|schema| !schema.is_empty() && !schema.eq_ignore_ascii_case("public"));
    let label = match schema {
        Some(schema) if include_schema => format!("{schema}.{}", table.name),
        _ => table.name.clone(),
    };
    let insert_text = if include_schema && open_quote.is_none() {
        format!(
            "{}.{}",
            quote_identifier(schema.unwrap_or_default(), dialect),
            quote_identifier(&table.name, dialect)
        )
    } else {
        insert_identifier(&table.name, dialect, open_quote)
    };

    Candidate {
        label,
        detail: table.kind.clone(),
        caret: insert_text.len(),
        insert_text,
        kind: CandidateKind::Table,
    }
}

fn snippet_candidates(indent: &str, matching: impl Fn(&Snippet) -> bool) -> Vec<Candidate> {
    sorted(
        SNIPPETS
            .iter()
            .filter(|snippet| matching(snippet))
            .map(|snippet| snippet_candidate(snippet, indent))
            .collect(),
    )
}

/// Table candidates, deduplicated by `(schema, name)`.
///
/// The same relation can be loaded under several catalog scopes; it must not be
/// listed twice in the popup.
fn table_candidates(
    tables: &[TableRef],
    qualified: bool,
    matching: impl Fn(&TableRef) -> bool,
    dialect: SqlDialect,
    open_quote: Option<OpenQuote>,
) -> Vec<Candidate> {
    let mut seen = HashSet::new();
    sorted(
        tables
            .iter()
            .filter(|table| matching(table))
            .filter(|table| {
                let schema = table
                    .schema
                    .as_deref()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                seen.insert((schema, table.name.to_ascii_lowercase()))
            })
            .map(|table| table_candidate(table, qualified, dialect, open_quote))
            .collect(),
    )
}

fn keyword_candidates(matching: impl Fn(&str) -> bool) -> Vec<Candidate> {
    sorted(
        KEYWORDS
            .iter()
            .filter(|keyword| matching(keyword))
            .map(|keyword| Candidate {
                label: (*keyword).to_string(),
                detail: "keyword".to_string(),
                insert_text: (*keyword).to_string(),
                caret: keyword.len(),
                kind: CandidateKind::Keyword,
            })
            .collect(),
    )
}

fn function_candidate(function: &BuiltinFunction) -> Candidate {
    let insert_text = format!("{}()", function.name);
    let caret = if function.has_args {
        function.name.len() + 1
    } else {
        function.name.len() + 2
    };
    Candidate {
        label: insert_text.clone(),
        detail: format!(
            "{} · {}",
            function.signature_detail,
            function.dialect_scope.label()
        ),
        insert_text,
        caret,
        kind: CandidateKind::Function,
    }
}

/// Built-in functions matching `prefix` and provided by `dialect`.
fn function_candidates(prefix: &str, dialect: SqlDialect) -> Vec<Candidate> {
    sorted(
        BUILTIN_FUNCTIONS
            .iter()
            .filter(|function| function.dialect_scope.matches(dialect))
            .filter(|function| function.name.to_ascii_lowercase().starts_with(prefix))
            .map(function_candidate)
            .collect(),
    )
}

/// Whether the keyword before the word under the caret expects a table name.
fn expects_table(line_prefix: &str) -> bool {
    matches!(
        previous_keyword(line_prefix).as_deref(),
        Some("FROM" | "JOIN" | "INTO" | "UPDATE" | "TABLE")
    )
}

/// A table named in the SQL statement around the caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableReference {
    /// Schema qualifier typed before the table name, without quotes or brackets.
    pub schema: Option<String>,
    /// Relation name, without quotes or brackets.
    pub name: String,
    /// Alias introduced by `AS alias` or a bare identifier after the table.
    pub alias: Option<String>,
}

/// Columns of one referenced table, as read from the completion cache.
#[derive(Debug, Clone, Copy)]
pub struct ColumnCandidateSource<'a> {
    /// The loaded table the columns belong to.
    pub table: &'a TableRef,
    /// Alias the statement uses for this table, when it has one.
    pub alias: Option<&'a str>,
    /// Columns of the table in declaration order.
    pub columns: &'a [ColumnMeta],
}

/// One lexical token of a SQL statement, as far as table extraction needs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    Quoted(String),
    Dot,
    Comma,
    LParen,
    RParen,
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | b'#') || !byte.is_ascii()
}

fn skip_string(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            index = (index + 2).min(bytes.len());
        } else if bytes[index] == b'\'' {
            if bytes.get(index + 1) == Some(&b'\'') {
                index += 2;
            } else {
                return index + 1;
            }
        } else {
            index += 1;
        }
    }
    bytes.len()
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            index = (index + 2).min(bytes.len());
        } else if bytes[index] == quote {
            if bytes.get(index + 1) == Some(&quote) {
                index += 2;
            } else {
                return index + 1;
            }
        } else {
            index += 1;
        }
    }
    bytes.len()
}

fn skip_bracket(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == b']' {
            if bytes.get(index + 1) == Some(&b']') {
                index += 2;
            } else {
                return index + 1;
            }
        } else {
            index += 1;
        }
    }
    bytes.len()
}

fn skip_line_comment(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 2;
    while index < bytes.len() && !matches!(bytes[index], b'\n' | b'\r') {
        index += 1;
    }
    index
}

fn skip_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 2;
    let mut depth = 1usize;
    while index < bytes.len() {
        if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') {
            depth += 1;
            index += 2;
        } else if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
            depth -= 1;
            index += 2;
            if depth == 0 {
                return index;
            }
        } else {
            index += 1;
        }
    }
    bytes.len()
}

/// Reads a quoted identifier starting at `start`, undoubling the closing quote.
fn read_quoted_identifier(sql: &str, start: usize, close: u8) -> (String, usize) {
    let bytes = sql.as_bytes();
    let mut value = String::new();
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == close {
            if bytes.get(index + 1) == Some(&close) {
                value.push(close as char);
                index += 2;
            } else {
                return (value, index + 1);
            }
        } else {
            let character = sql[index..].chars().next().expect("valid utf-8 boundary");
            value.push(character);
            index += character.len_utf8();
        }
    }
    (value, bytes.len())
}

/// Byte range of the statement containing `caret`, bounded by unquoted `;`.
fn statement_range(sql: &str, caret: usize) -> Range<usize> {
    let caret = caret.min(sql.len());
    let bytes = sql.as_bytes();
    let mut start = 0usize;
    let mut end = bytes.len();
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        match byte {
            b'\'' => index = skip_string(bytes, index),
            b'"' => index = skip_quoted(bytes, index, b'"'),
            b'`' => index = skip_quoted(bytes, index, b'`'),
            b'[' => index = skip_bracket(bytes, index),
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                index = skip_line_comment(bytes, index);
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index = skip_block_comment(bytes, index);
            }
            b';' => {
                if index < caret {
                    start = index + 1;
                } else {
                    end = index;
                    break;
                }
                index += 1;
            }
            _ => index += 1,
        }
    }
    start..end.max(start)
}

fn tokenize(sql: &str) -> Vec<Token> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        match byte {
            b'\'' => index = skip_string(bytes, index),
            b'"' => {
                let (value, next) = read_quoted_identifier(sql, index, b'"');
                tokens.push(Token::Quoted(value));
                index = next;
            }
            b'`' => {
                let (value, next) = read_quoted_identifier(sql, index, b'`');
                tokens.push(Token::Quoted(value));
                index = next;
            }
            b'[' => {
                let (value, next) = read_quoted_identifier(sql, index, b']');
                tokens.push(Token::Quoted(value));
                index = next;
            }
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                index = skip_line_comment(bytes, index);
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index = skip_block_comment(bytes, index);
            }
            b'.' => {
                tokens.push(Token::Dot);
                index += 1;
            }
            b',' => {
                tokens.push(Token::Comma);
                index += 1;
            }
            b'(' => {
                tokens.push(Token::LParen);
                index += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                index += 1;
            }
            _ if is_ident_byte(byte) => {
                let start = index;
                while index < bytes.len() && is_ident_byte(bytes[index]) {
                    index += 1;
                }
                tokens.push(Token::Word(sql[start..index].to_string()));
            }
            _ => index += 1,
        }
    }
    tokens
}

/// Keywords that end a table reference instead of naming an alias.
fn is_reserved_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "SELECT"
            | "FROM"
            | "WHERE"
            | "GROUP"
            | "ORDER"
            | "HAVING"
            | "BY"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "CROSS"
            | "JOIN"
            | "ON"
            | "USING"
            | "OUTER"
            | "NATURAL"
            | "UPDATE"
            | "SET"
            | "INTO"
            | "VALUES"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "EXCEPT"
            | "INTERSECT"
            | "AS"
            | "AND"
            | "OR"
            | "FOR"
            | "WITH"
            | "RETURNING"
            | "DELETE"
            | "INSERT"
            | "WHEN"
            | "THEN"
            | "ELSE"
            | "END"
            | "CASE"
            | "DISTINCT"
            | "ALL"
            | "ASC"
            | "DESC"
            | "NULL"
            | "NOT"
            | "IS"
            | "IN"
            | "LIKE"
            | "ILIKE"
            | "BETWEEN"
            | "EXISTS"
            | "WINDOW"
            | "FETCH"
            | "FIRST"
            | "NEXT"
            | "ROWS"
            | "ONLY"
            | "OVER"
            | "PARTITION"
            | "LATERAL"
            | "APPLY"
            | "TABLESAMPLE"
            | "QUALIFY"
            | "LOCK"
            | "NOWAIT"
            | "SKIP"
            | "TIES"
            | "TRUE"
            | "FALSE"
    )
}

fn identifier_at(tokens: &[Token], index: usize) -> Option<String> {
    match tokens.get(index)? {
        Token::Word(word) => Some(word.clone()),
        Token::Quoted(ident) => Some(ident.clone()),
        _ => None,
    }
}

fn table_identifier_at(tokens: &[Token], index: usize) -> Option<String> {
    match tokens.get(index)? {
        Token::Word(word) if !is_reserved_keyword(word) => Some(word.clone()),
        Token::Quoted(ident) => Some(ident.clone()),
        _ => None,
    }
}

fn parse_table_reference(tokens: &[Token], start: usize) -> Option<(TableReference, usize)> {
    let mut parts = Vec::new();
    let mut index = start;
    loop {
        let part = table_identifier_at(tokens, index)?;
        parts.push(part);
        index += 1;
        if matches!(tokens.get(index), Some(Token::Dot)) {
            index += 1;
        } else {
            break;
        }
    }

    let name = parts.pop()?;
    let schema = parts.pop();
    let mut alias = None;
    if let Some(Token::Word(word)) = tokens.get(index) {
        if word.eq_ignore_ascii_case("AS") {
            if let Some(value) = identifier_at(tokens, index + 1) {
                alias = Some(value);
                index += 2;
            } else {
                index += 1;
            }
        } else if !is_reserved_keyword(word) {
            alias = Some(word.clone());
            index += 1;
        }
    } else if let Some(value) = identifier_at(tokens, index) {
        alias = Some(value);
        index += 1;
    }

    Some((
        TableReference {
            schema,
            name,
            alias,
        },
        index,
    ))
}

/// Tables named by the SQL statement containing `caret`.
///
/// The statement is selected between unquoted `;` boundaries around the caret,
/// so completions before `FROM` still see a table named later in the same
/// statement. References following `FROM`, `JOIN`, `UPDATE` and `INTO` are
/// recognised, including schema-qualified names, quoted/bracketed identifiers,
/// aliases and comma-separated `FROM` lists.
pub fn referenced_tables(sql: &str, caret: usize) -> Vec<TableReference> {
    let range = statement_range(sql, caret);
    let tokens = tokenize(&sql[range]);
    let mut references = Vec::new();
    let mut index = 0usize;

    while index < tokens.len() {
        let Some(Token::Word(word)) = tokens.get(index) else {
            index += 1;
            continue;
        };
        let from_clause = word.eq_ignore_ascii_case("FROM");
        let is_reference_keyword = from_clause
            || word.eq_ignore_ascii_case("JOIN")
            || word.eq_ignore_ascii_case("UPDATE")
            || word.eq_ignore_ascii_case("INTO");
        if !is_reference_keyword {
            index += 1;
            continue;
        }

        let Some((reference, next)) = parse_table_reference(&tokens, index + 1) else {
            index += 1;
            continue;
        };
        references.push(reference);
        let mut cursor = next;
        if from_clause {
            while matches!(tokens.get(cursor), Some(Token::Comma)) {
                let Some((reference, next)) = parse_table_reference(&tokens, cursor + 1) else {
                    break;
                };
                references.push(reference);
                cursor = next;
            }
        }
        index = cursor;
    }

    references
}

/// Matches extracted references against the loaded tables of the active database.
///
/// Comparison ignores ASCII case. A reference that names a schema only matches
/// tables of that schema; without one, a table in `public` is preferred when
/// several schemas define the same name. Duplicate `(table, alias)` pairs are
/// returned once.
pub fn match_referenced_tables(
    refs: &[TableReference],
    loaded_tables: &[TableRef],
) -> Vec<(TableRef, Option<String>)> {
    let mut seen = HashSet::new();
    let mut matched = Vec::new();

    for reference in refs {
        let candidates: Vec<&TableRef> = loaded_tables
            .iter()
            .filter(|table| {
                table.name.eq_ignore_ascii_case(&reference.name)
                    && match reference.schema.as_deref() {
                        Some(schema) => table
                            .schema
                            .as_deref()
                            .is_some_and(|table_schema| table_schema.eq_ignore_ascii_case(schema)),
                        None => true,
                    }
            })
            .collect();
        let table = match reference.schema {
            Some(_) => candidates.first().copied(),
            None => candidates
                .iter()
                .find(|table| {
                    table
                        .schema
                        .as_deref()
                        .is_some_and(|schema| schema.eq_ignore_ascii_case("public"))
                })
                .copied()
                .or_else(|| candidates.first().copied()),
        };
        let Some(table) = table else {
            continue;
        };

        let key = (
            table.schema.as_deref().unwrap_or("").to_ascii_lowercase(),
            table.name.to_ascii_lowercase(),
            reference
                .alias
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase(),
        );
        if seen.insert(key) {
            matched.push((table.clone(), reference.alias.clone()));
        }
    }

    matched
}

/// Whether the word under the caret sits in a column expression slot.
fn expects_column(line_prefix: &str) -> bool {
    if expects_table(line_prefix) {
        return false;
    }

    let word_len = word_suffix_len(line_prefix);
    let before_word = line_prefix[..line_prefix.len() - word_len].trim_end();
    if [",", "=", "(", "<", ">", "!=", "<>", "<=", ">="]
        .iter()
        .any(|operator| before_word.ends_with(operator))
    {
        return true;
    }

    matches!(
        previous_keyword(line_prefix).as_deref(),
        Some(
            "SELECT"
                | "DISTINCT"
                | "WHERE"
                | "AND"
                | "OR"
                | "ON"
                | "BY"
                | "HAVING"
                | "SET"
                | "CASE"
                | "WHEN"
                | "THEN"
                | "ELSE"
                | "RETURNING"
        )
    )
}

/// The schema qualifier typed before a dotted table name, if any.
///
/// `SELECT * FROM auth.us` and `SELECT * FROM auth.` both yield `Some("auth")`:
/// the qualifier is the identifier immediately before the dot. A dotted chain
/// such as `public.auth.us` yields `auth`, the last qualifier.
pub fn schema_qualifier(line_prefix: &str) -> Option<&str> {
    schema_qualifier_with_quote(line_prefix, None)
}

/// The schema qualifier typed before a dotted table name, allowing an opening
/// identifier delimiter between the dot and the typed word (`auth."Con`).
fn schema_qualifier_with_quote(line_prefix: &str, open_quote: Option<char>) -> Option<&str> {
    let word_len = word_suffix_len(line_prefix);
    let before_word = &line_prefix[..line_prefix.len() - word_len];
    let before_dot = match open_quote {
        Some(quote) => before_word.strip_suffix(quote)?,
        None => before_word,
    };
    let qualifier = before_dot.strip_suffix('.')?;
    let schema_len = word_suffix_len(qualifier);
    if schema_len == 0 {
        return None;
    }
    Some(&qualifier[qualifier.len() - schema_len..])
}

/// Whether `table` lives in `schema`; every table matches when no schema was typed.
fn in_schema(table: &TableRef, schema: Option<&str>) -> bool {
    match schema {
        Some(schema) => table
            .schema
            .as_deref()
            .is_some_and(|table_schema| table_schema.eq_ignore_ascii_case(schema)),
        None => true,
    }
}

/// Byte offset where the last two identifier words start, when they are
/// separated by whitespace only.
///
/// A comma or a dot does not separate the words of a keyword: `group, b` must
/// not be read as a prefix of `GROUP BY`, otherwise accepting the keyword would
/// rewrite only `b` and leave `group, GROUP BY` behind.
fn two_word_start(line_prefix: &str) -> Option<usize> {
    let last_len = word_suffix_len(line_prefix);
    let before = &line_prefix[..line_prefix.len() - last_len];
    let trimmed = before.trim_end_matches([' ', '\t']);
    if trimmed.len() == before.len() {
        return None;
    }

    let second_len = word_suffix_len(trimmed);
    if second_len == 0 {
        return None;
    }
    Some(trimmed.len() - second_len)
}

/// The last two identifier words of `line_prefix`, lowercased and joined by a
/// single space.
///
/// Multiword keywords such as `ORDER BY` are matched against this phrase, so
/// typing `order b` still offers `ORDER BY` even though the current word only
/// spans `b`. The two words must be separated by whitespace only, keeping the
/// phrase in sync with [`keyword_match_start`].
fn trailing_phrase(line_prefix: &str) -> String {
    let last_len = word_suffix_len(line_prefix);
    if last_len == 0 {
        return previous_keyword(line_prefix)
            .map(|keyword| keyword.to_ascii_lowercase())
            .unwrap_or_default();
    }

    let last_start = line_prefix.len() - last_len;
    match two_word_start(line_prefix) {
        Some(start) => format!(
            "{} {}",
            line_prefix[start..last_start].trim_end(),
            &line_prefix[last_start..]
        )
        .to_ascii_lowercase(),
        None => line_prefix[last_start..].to_ascii_lowercase(),
    }
}

/// Whether `keyword` matches the typed prefix or the last two-word phrase.
fn keyword_matches(keyword: &str, prefix: &str, phrase: &str) -> bool {
    let keyword = keyword.to_ascii_lowercase();
    keyword.starts_with(prefix) || keyword.starts_with(phrase)
}

/// Byte offset where a two-word keyword match starts inside `line_prefix`.
///
/// Typing `order b` offers `ORDER BY`, and accepting it must replace the whole
/// phrase rather than only the trailing `b`. Returns `None` when the last two
/// words are not separated by whitespace only or do not form a multiword prefix
/// of `keyword`.
pub fn keyword_match_start(line_prefix: &str, keyword: &str) -> Option<usize> {
    let start = two_word_start(line_prefix)?;
    let last_len = word_suffix_len(line_prefix);
    let last_start = line_prefix.len() - last_len;
    let phrase = format!(
        "{} {}",
        line_prefix[start..last_start].trim_end(),
        &line_prefix[last_start..]
    );

    keyword
        .to_ascii_lowercase()
        .starts_with(&phrase.to_ascii_lowercase())
        .then_some(start)
}

fn distinct_table_count(sources: &[ColumnCandidateSource<'_>]) -> usize {
    let mut seen = HashSet::new();
    for source in sources {
        let schema = source
            .table
            .schema
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        seen.insert((schema, source.table.name.to_ascii_lowercase()));
    }
    seen.len()
}

/// Column candidates matching `prefix`, preserving each table's column order.
///
/// The same column name offered by several referenced tables is listed once.
/// The detail names the owning table when more than one table is referenced or
/// when `include_table` is forced (for an alias-qualified completion).
fn column_candidates(
    sources: &[ColumnCandidateSource<'_>],
    prefix: &str,
    include_table: bool,
    dialect: SqlDialect,
    open_quote: Option<OpenQuote>,
) -> Vec<Candidate> {
    let include_table = include_table || distinct_table_count(sources) > 1;
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();

    for source in sources {
        for column in source.columns {
            let name = column.name.to_ascii_lowercase();
            if !prefix.is_empty() && !name.starts_with(prefix) {
                continue;
            }
            if !seen.insert(name) {
                continue;
            }
            let type_name = column.type_name.as_deref().unwrap_or("unknown");
            let detail = if include_table {
                format!("{type_name} · {}", source.table.name)
            } else {
                type_name.to_string()
            };
            let insert_text = insert_identifier(&column.name, dialect, open_quote);
            candidates.push(Candidate {
                label: column.name.clone(),
                detail,
                caret: insert_text.len(),
                insert_text,
                kind: CandidateKind::Column,
            });
        }
    }

    candidates
}

/// Candidate rows for the completion popup, ranked by relevance.
///
/// `statement` is the full SQL text and `caret` the byte offset of the cursor,
/// so referenced tables after the caret still contribute columns. Buckets are
/// emitted whole: an exact snippet trigger, snippet prefixes, columns, tables,
/// keyword prefixes and finally tables that merely contain the word. After
/// `FROM`, `JOIN`, `INTO`, `UPDATE` and `TABLE` the table buckets come first. In
/// a column position (for example after `SELECT`, `WHERE` or `ORDER BY`) the
/// columns of referenced tables come first. After an alias or table qualifier
/// such as `o.` only that table's columns are offered; after a schema qualifier
/// such as `auth.` only tables of that schema are offered and their bare name
/// is inserted. Nothing is offered inside a string or a comment. The list is
/// capped at [`MAX_CANDIDATES`]. An empty word yields nothing unless the popup
/// was invoked explicitly, in which case snippets and tables (and referenced
/// columns in a column slot) are offered.
pub fn completion_candidates(
    statement: &str,
    caret: usize,
    tables: &[TableRef],
    columns: &[ColumnCandidateSource<'_>],
    invoked: bool,
    dialect: SqlDialect,
) -> Vec<Candidate> {
    let caret = caret.min(statement.len());
    let Some(text_before_caret) = statement.get(..caret) else {
        return Vec::new();
    };
    let open_delimiter = open_identifier_quote(text_before_caret, dialect);
    if open_delimiter.is_none() && in_string_or_comment(text_before_caret) {
        return Vec::new();
    }

    let closing_follows = open_delimiter.is_some_and(|delimiter| {
        let closing = match delimiter {
            '[' => b']',
            '`' => b'`',
            _ => b'"',
        };
        statement.as_bytes().get(caret) == Some(&closing)
    });
    let open_quote =
        open_delimiter.map(|delimiter| OpenQuote::from_delimiter(delimiter, closing_follows));

    let line = line_prefix(text_before_caret);
    let indent: String = line
        .chars()
        .take_while(|character| matches!(character, ' ' | '\t'))
        .collect();
    let word_len = word_suffix_len(line);
    let prefix = line[line.len() - word_len..].to_ascii_lowercase();
    let phrase = trailing_phrase(line);
    let schema = schema_qualifier_with_quote(line, open_delimiter);
    let qualified = schema.is_none();

    if let Some(qualifier) = schema {
        let matched: Vec<ColumnCandidateSource<'_>> = columns
            .iter()
            .copied()
            .filter(|source| {
                source
                    .alias
                    .is_some_and(|alias| alias.eq_ignore_ascii_case(qualifier))
                    || source.table.name.eq_ignore_ascii_case(qualifier)
            })
            .collect();
        if !matched.is_empty() {
            let mut candidates = column_candidates(&matched, &prefix, true, dialect, open_quote);
            candidates.truncate(MAX_CANDIDATES);
            return candidates;
        }
    }

    let table_slot = expects_table(line) || schema.is_some();
    let expression_slot = !table_slot && expects_column(line);
    let column_slot = expression_slot && !columns.is_empty();

    if prefix.is_empty() {
        if schema.is_some() {
            let mut candidates = table_candidates(
                tables,
                qualified,
                |table| in_schema(table, schema),
                dialect,
                open_quote,
            );
            candidates.truncate(MAX_CANDIDATES);
            return candidates;
        }

        if !invoked {
            return Vec::new();
        }

        let mut candidates = Vec::new();
        if column_slot {
            candidates.extend(column_candidates(columns, "", false, dialect, open_quote));
        }
        if open_quote.is_none() {
            candidates.extend(snippet_candidates(&indent, |_| true));
        }
        candidates.extend(table_candidates(
            tables,
            qualified,
            |_| true,
            dialect,
            open_quote,
        ));
        if !table_slot && open_quote.is_none() {
            candidates.extend(function_candidates("", dialect));
        }
        candidates.truncate(MAX_CANDIDATES);
        return candidates;
    }

    let exact = if open_quote.is_some() {
        Vec::new()
    } else {
        snippet_candidates(&indent, |snippet| {
            snippet.trigger.eq_ignore_ascii_case(&prefix)
        })
    };
    let snippet_prefixes = if open_quote.is_some() {
        Vec::new()
    } else {
        snippet_candidates(&indent, |snippet| {
            let trigger = snippet.trigger.to_ascii_lowercase();
            trigger.starts_with(&prefix) && trigger != prefix
        })
    };
    let table_prefixes = table_candidates(
        tables,
        qualified,
        |table| in_schema(table, schema) && table.name.to_ascii_lowercase().starts_with(&prefix),
        dialect,
        open_quote,
    );
    let keyword_prefixes = if open_quote.is_some() {
        Vec::new()
    } else {
        keyword_candidates(|keyword| keyword_matches(keyword, &prefix, &phrase))
    };
    let table_contains = table_candidates(
        tables,
        qualified,
        |table| {
            let name = table.name.to_ascii_lowercase();
            in_schema(table, schema) && name.contains(&prefix) && !name.starts_with(&prefix)
        },
        dialect,
        open_quote,
    );
    let column_matches = if column_slot {
        column_candidates(columns, &prefix, false, dialect, open_quote)
    } else {
        Vec::new()
    };
    // Functions never follow a schema/alias dot qualifier (`dbo.`, `o.`),
    // a table-name slot, or an open quoted identifier.
    let function_matches = if table_slot || open_quote.is_some() {
        Vec::new()
    } else {
        function_candidates(&prefix, dialect)
    };

    let mut buckets = if table_slot {
        vec![
            table_prefixes,
            table_contains,
            exact,
            snippet_prefixes,
            keyword_prefixes,
        ]
    } else if expression_slot {
        vec![
            column_matches,
            function_matches,
            exact,
            snippet_prefixes,
            table_prefixes,
            keyword_prefixes,
            table_contains,
        ]
    } else {
        vec![
            exact,
            snippet_prefixes,
            function_matches,
            table_prefixes,
            keyword_prefixes,
            table_contains,
        ]
    };

    let mut candidates = Vec::new();
    for bucket in &mut buckets {
        candidates.extend(std::mem::take(bucket));
    }
    candidates.truncate(MAX_CANDIDATES);
    candidates
}

/// The byte range of `prefix` at (or inside) `label`, for highlighting the
/// matched part of a completion label.
///
/// Comparison ignores ASCII case and the returned range always falls on
/// character boundaries. An empty prefix paints nothing.
pub fn highlight_prefix(prefix: &str, label: &str) -> Option<Range<usize>> {
    if prefix.is_empty() || prefix.len() > label.len() {
        return None;
    }

    for start in 0..=label.len() - prefix.len() {
        let end = start + prefix.len();
        if !label.is_char_boundary(start) || !label.is_char_boundary(end) {
            continue;
        }
        if label[start..end].eq_ignore_ascii_case(prefix) {
            return Some(start..end);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(schema: &str, name: &str, kind: &str) -> TableRef {
        TableRef {
            schema: Some(schema.to_string()),
            name: name.to_string(),
            kind: kind.to_string(),
            row_estimate: None,
        }
    }

    fn complete_with_dialect(
        text: &str,
        tables: &[TableRef],
        invoked: bool,
        dialect: SqlDialect,
    ) -> Vec<Candidate> {
        completion_candidates(text, text.len(), tables, &[], invoked, dialect)
    }

    fn complete(text: &str, tables: &[TableRef], invoked: bool) -> Vec<Candidate> {
        complete_with_dialect(text, tables, invoked, SqlDialect::Postgres)
    }

    #[test]
    fn sel_expands_with_the_caret_after_from() {
        let found = match_trigger("sel").expect("sel matches");
        assert_eq!(found.range, 0..3);
        assert_eq!(found.text, "SELECT * FROM ");
        assert_eq!(found.caret, 14);
    }

    #[test]
    fn selw_keeps_the_where_clause_and_returns_to_the_table_slot() {
        let found = match_trigger("selw").expect("selw matches");
        assert_eq!(found.range, 0..4);
        assert_eq!(found.text, "SELECT * FROM  WHERE ");
        assert_eq!(found.caret, 14);
        assert_eq!(&found.text[..14], "SELECT * FROM ");
    }

    #[test]
    fn the_trigger_range_covers_only_the_word() {
        let found = match_trigger("  SELECT * FROM sel").expect("sel matches");
        assert_eq!(found.range, 16..19);
        assert_eq!(found.text, "SELECT * FROM ");
    }

    #[test]
    fn every_template_matches_its_documented_body_and_caret() {
        for (trigger, caret, text) in [
            ("sel", 14, "SELECT * FROM "),
            ("selw", 14, "SELECT * FROM  WHERE "),
            ("selc", 21, "SELECT COUNT(*) FROM "),
            ("sel1", 14, "SELECT * FROM  LIMIT 100"),
            ("seld", 16, "SELECT DISTINCT  FROM "),
            ("ins", 12, "INSERT INTO  () VALUES ()"),
            ("upd", 7, "UPDATE  SET  WHERE "),
            ("del", 12, "DELETE FROM  WHERE "),
            ("lj", 10, "LEFT JOIN  ON "),
            ("ij", 11, "INNER JOIN  ON "),
            ("gb", 9, "GROUP BY "),
            ("ob", 9, "ORDER BY  DESC"),
            ("exp", 16, "EXPLAIN ANALYZE "),
        ] {
            let found = match_trigger(trigger).expect("trigger matches");
            assert_eq!(found.caret, caret, "{trigger} caret");
            assert_eq!(found.text, text, "{trigger} text");
        }
    }

    #[test]
    fn cte_expands_across_lines_and_preserves_the_block_indent() {
        let found = match_trigger("    cte").expect("indented cte matches");
        assert_eq!(found.range, 4..7);
        assert_eq!(
            found.text,
            "WITH  AS (\n        SELECT *\n        FROM \n    )\n    SELECT * FROM "
        );
        assert_eq!(found.caret, 5);
        assert!(found.text[..found.caret].ends_with("WITH "));
    }

    #[test]
    fn ct_expands_a_multiline_create_table_statement() {
        let found = match_trigger("ct").expect("ct matches");
        assert_eq!(
            found.text,
            "CREATE TABLE  (\n    id BIGSERIAL PRIMARY KEY\n);"
        );
        assert_eq!(found.caret, 13);

        let indented = match_trigger("\tct").expect("indented ct matches");
        assert_eq!(
            indented.text,
            "CREATE TABLE  (\n\t    id BIGSERIAL PRIMARY KEY\n\t);"
        );
        assert_eq!(indented.caret, 13);
    }

    #[test]
    fn indentation_only_shifts_continuation_lines() {
        let plain = expand(find("cte").expect("cte exists").body, "");
        let indented = expand(find("cte").expect("cte exists").body, "    ");
        assert_eq!(indented.caret, plain.caret);
        assert_eq!(
            indented.text.len() - plain.text.len(),
            4 * 4,
            "four continuation lines gain four spaces each"
        );
    }

    #[test]
    fn triggers_are_matched_ignoring_ascii_case() {
        let found = match_trigger("SEL").expect("uppercase trigger matches");
        assert_eq!(found.text, "SELECT * FROM ");
        assert!(find("Sel1").is_some());
        assert!(find("sel1").is_some());
    }

    #[test]
    fn a_dotted_name_never_expands() {
        assert!(match_trigger("t.sel").is_none());
        assert!(match_trigger("public.selw").is_none());
    }

    #[test]
    fn quoted_names_and_strings_never_expand() {
        assert!(match_trigger("'sel").is_none());
        assert!(match_trigger("SELECT 'sel").is_none());
        assert!(match_trigger("\"sel").is_none());
        assert!(match_trigger("SELECT \"sel").is_none());
        assert!(match_trigger("`sel").is_none());
    }

    #[test]
    fn comments_never_expand() {
        assert!(match_trigger("-- sel").is_none());
        assert!(match_trigger("SELECT 1 -- sel").is_none());
        assert!(match_trigger("/* sel").is_none());
        assert!(match_trigger("/* x */ sel").is_some());
        assert!(match_trigger("SELECT '--' , sel").is_some());
    }

    #[test]
    fn a_word_must_be_the_whole_trigger() {
        assert!(match_trigger("xsel").is_none());
        assert!(match_trigger("sele").is_none());
        assert!(match_trigger("s").is_none());
        assert!(match_trigger("").is_none());
    }

    #[test]
    fn the_character_before_the_word_must_start_a_token() {
        assert!(match_trigger("sel").is_some());
        assert!(match_trigger("  sel").is_some());
        assert!(match_trigger("\tsel").is_some());
        assert!(match_trigger("(sel").is_some());
        assert!(match_trigger(",sel").is_some());
        assert!(match_trigger(";sel").is_some());
        assert!(match_trigger("xsel").is_none());
        assert!(match_trigger("_sel").is_none());
    }

    #[test]
    fn digit_triggers_are_words() {
        let found = match_trigger("sel1").expect("sel1 matches");
        assert_eq!(found.range, 0..4);
        assert_eq!(found.text, "SELECT * FROM  LIMIT 100");
        assert_eq!(word_suffix_len("sel1"), 4);
        assert_eq!(word_suffix_len("a.b"), 1);
        assert_eq!(word_suffix_len(""), 0);
        assert_eq!(word_suffix_len("şel"), 2);
    }

    #[test]
    fn a_body_without_a_marker_puts_the_caret_at_the_end() {
        let expansion = expand("SELECT 1", "");
        assert_eq!(expansion.text, "SELECT 1");
        assert_eq!(expansion.caret, 8);

        let expansion = expand("SELECT 1", "  ");
        assert_eq!(expansion.caret, 8);
    }

    #[test]
    fn a_multi_line_body_indents_every_line_but_the_first() {
        let expansion = expand("a\nb\nc", "  ");
        assert_eq!(expansion.text, "a\n  b\n  c");
        assert_eq!(expansion.caret, expansion.text.len());
    }

    #[test]
    fn previous_keyword_reads_the_word_before_the_one_being_typed() {
        assert_eq!(
            previous_keyword("SELECT * FROM us").as_deref(),
            Some("FROM")
        );
        assert_eq!(previous_keyword("SELECT * FROM ").as_deref(), Some("FROM"));
        assert_eq!(previous_keyword("select * from ").as_deref(), Some("FROM"));
        assert_eq!(previous_keyword(""), None);
        assert_eq!(previous_keyword("sel"), None);
    }

    #[test]
    fn candidates_rank_an_exact_trigger_first() {
        let candidates = complete("sel", &[], false);
        assert_eq!(candidates[0].label, "sel");
        assert_eq!(candidates[0].kind, CandidateKind::Snippet);
        let exact = candidates
            .iter()
            .position(|candidate| candidate.label == "sel")
            .expect("exact trigger");
        let prefix = candidates
            .iter()
            .position(|candidate| candidate.label == "selw")
            .expect("prefix trigger");
        assert!(exact < prefix);
    }

    #[test]
    fn candidates_are_matched_ignoring_case() {
        let candidates = complete("SEL", &[], false);
        assert_eq!(candidates[0].label, "sel");
    }

    #[test]
    fn tables_come_first_after_table_keywords() {
        let tables = vec![
            table("public", "users", "table"),
            table("auth", "user_roles", "view"),
        ];

        for prefix in [
            "SELECT * FROM us",
            "SELECT * FROM t LEFT JOIN us",
            "INSERT INTO us",
            "UPDATE us",
            "CREATE TABLE us",
        ] {
            let candidates = complete(prefix, &tables, false);
            assert_eq!(candidates[0].kind, CandidateKind::Table, "{prefix}");
            assert!(
                candidates
                    .iter()
                    .any(|candidate| candidate.label == "users"),
                "{prefix}"
            );
        }

        let candidates = complete("SELECT * FROM users", &tables, false);
        assert_eq!(candidates[0].label, "users");
        assert_eq!(candidates[0].detail, "table");
        assert_eq!(candidates[0].insert_text, "users");

        let candidates = complete("SELECT * FROM user_", &tables, false);
        assert_eq!(candidates[0].label, "auth.user_roles");
        assert_eq!(candidates[0].insert_text, "auth.user_roles");
        assert_eq!(candidates[0].caret, "auth.user_roles".len());
    }

    #[test]
    fn snippets_still_lead_outside_of_table_positions() {
        let tables = vec![table("public", "sel_log", "table")];
        let candidates = complete("sel", &tables, false);
        assert_eq!(candidates[0].label, "sel");
        assert_ne!(candidates[0].kind, CandidateKind::Table);
    }

    #[test]
    fn an_empty_word_offers_nothing_until_invoked() {
        let tables = vec![table("public", "users", "table")];
        assert!(complete("", &tables, false).is_empty());
        assert!(complete("SELECT * FROM ", &tables, false).is_empty());

        let candidates = complete("SELECT * FROM ", &tables, true);
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.kind == CandidateKind::Snippet)
        );
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.kind == CandidateKind::Table)
        );
    }

    #[test]
    fn candidates_are_capped_at_forty() {
        let tables: Vec<_> = (0..60)
            .map(|index| table("public", &format!("table_{index:02}"), "table"))
            .collect();
        let candidates = complete("table_", &tables, false);
        assert_eq!(candidates.len(), MAX_CANDIDATES);
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.kind == CandidateKind::Table)
        );
    }

    #[test]
    fn snippet_details_show_the_first_line_and_the_description() {
        let candidate = snippet_candidate(find("selw").expect("selw exists"), "");
        assert_eq!(candidate.label, "selw");
        assert_eq!(candidate.detail, "SELECT * FROM  WHERE · Select with WHERE");
        assert_eq!(candidate.insert_text, "SELECT * FROM  WHERE ");
        assert_eq!(candidate.caret, 14);
    }

    #[test]
    fn popup_snippets_inherit_the_line_indentation() {
        let candidates = complete("    cte", &[], true);
        let cte = candidates
            .iter()
            .find(|candidate| candidate.label == "cte")
            .expect("cte is offered");
        assert_eq!(
            cte.insert_text,
            "WITH  AS (\n        SELECT *\n        FROM \n    )\n    SELECT * FROM "
        );
        assert_eq!(cte.caret, 5);

        let candidates = complete("\tct", &[], true);
        let ct = candidates
            .iter()
            .find(|candidate| candidate.label == "ct")
            .expect("ct is offered");
        assert_eq!(
            ct.insert_text,
            "CREATE TABLE  (\n\t    id BIGSERIAL PRIMARY KEY\n\t);"
        );
        assert_eq!(ct.caret, 13);
    }

    #[test]
    fn a_schema_qualifier_filters_tables_and_is_not_inserted_twice() {
        let tables = vec![
            table("public", "users", "table"),
            table("auth", "users", "table"),
            table("auth", "user_roles", "view"),
        ];

        let candidates = complete("SELECT * FROM auth.us", &tables, false);
        assert_eq!(candidates[0].kind, CandidateKind::Table);
        assert!(
            candidates
                .iter()
                .filter(|candidate| candidate.kind == CandidateKind::Table)
                .all(|candidate| !candidate.insert_text.starts_with("auth.")),
            "tables after a typed qualifier insert their bare name"
        );
        let users = candidates
            .iter()
            .find(|candidate| candidate.label == "users")
            .expect("auth.users is offered");
        assert_eq!(users.insert_text, "users");
        assert_eq!(
            format!("SELECT * FROM auth.{}", users.insert_text),
            "SELECT * FROM auth.users",
            "the typed qualifier must not be repeated"
        );

        let candidates = complete("SELECT * FROM auth.", &tables, false);
        let labels: Vec<_> = candidates
            .iter()
            .map(|candidate| candidate.label.clone())
            .collect();
        assert_eq!(labels, ["user_roles", "users"]);
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.kind == CandidateKind::Table)
        );
        assert_eq!(candidates[0].insert_text, "user_roles");
        assert_eq!(
            format!("SELECT * FROM auth.{}", candidates[0].insert_text),
            "SELECT * FROM auth.user_roles"
        );

        let candidates = complete("SELECT * FROM AUTH.US", &tables, false);
        let users = candidates
            .iter()
            .find(|candidate| candidate.label == "users")
            .expect("the schema filter ignores ASCII case");
        assert_eq!(users.insert_text, "users");
    }

    #[test]
    fn duplicate_tables_from_multiple_catalog_scopes_are_listed_once() {
        let tables = vec![
            table("public", "users", "table"),
            table("public", "users", "table"),
            table("auth", "user_roles", "view"),
            table("auth", "user_roles", "view"),
        ];

        let candidates = complete("SELECT * FROM us", &tables, false);
        assert_eq!(
            candidates
                .iter()
                .filter(|candidate| candidate.label == "users")
                .count(),
            1
        );

        let candidates = complete("SELECT * FROM auth.user", &tables, false);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].label, "user_roles");
    }

    #[test]
    fn a_word_separated_by_a_comma_never_starts_a_multiword_keyword() {
        assert_eq!(trailing_phrase("group, b"), "b");
        assert_eq!(keyword_match_start("group, b", "GROUP BY"), None);
        let candidates = complete("group, b", &[], false);
        assert!(
            !candidates
                .iter()
                .any(|candidate| candidate.label == "GROUP BY"),
            "a comma must not be read as keyword whitespace"
        );

        assert_eq!(trailing_phrase("group b"), "group b");
        assert_eq!(keyword_match_start("group b", "GROUP BY"), Some(0));
    }

    #[test]
    fn keyword_candidates_cover_prefixes() {
        let candidates = complete("coun", &[], false);
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.label == "COUNT()"
                    && candidate.kind == CandidateKind::Function
                    && candidate.detail == "COUNT(expr) · function")
        );
        let candidates = complete("order b", &[], false);
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.label == "ORDER BY"
                    && candidate.kind == CandidateKind::Keyword)
        );
        let candidates = complete("group b", &[], false);
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.label == "GROUP BY")
        );
        assert_eq!(trailing_phrase("SELECT * FROM ord"), "from ord");
        assert_eq!(trailing_phrase("order b"), "order b");

        assert_eq!(keyword_match_start("order b", "ORDER BY"), Some(0));
        assert_eq!(
            keyword_match_start("SELECT * FROM order b", "ORDER BY"),
            Some(14)
        );
        assert_eq!(keyword_match_start("order  b", "ORDER BY"), Some(0));
        assert_eq!(keyword_match_start("b", "BETWEEN"), None);
        assert_eq!(keyword_match_start("order b", "BETWEEN"), None);
    }

    #[test]
    fn tsql_functions_are_dialect_aware_and_no_arg_functions_caret_follows_parens() {
        let sql = "SELECT * FROM dbo.OBOP_ORDER WHERE CREATE_TIME = GETDA";
        let candidates = complete_with_dialect(sql, &[], false, SqlDialect::TSql);
        let getdate = candidates
            .iter()
            .find(|candidate| candidate.label == "GETDATE()")
            .expect("GETDATE() is offered");
        assert_eq!(getdate.kind, CandidateKind::Function);
        assert_eq!(getdate.insert_text, "GETDATE()");
        assert_eq!(
            getdate.caret,
            "GETDATE()".len(),
            "a no-argument function leaves the caret after the closing parenthesis"
        );
        assert_eq!(getdate.detail, "GETDATE() · T-SQL");
        assert!(
            !candidates
                .iter()
                .any(|candidate| candidate.label == "DATE_TRUNC()"),
            "Postgres-only DATE_TRUNC() must not be offered in T-SQL"
        );

        let sql = "SELECT * FROM dbo.OBOP_ORDER WHERE CREATE_TIME = GET";
        let candidates = complete_with_dialect(sql, &[], false, SqlDialect::TSql);
        let labels: Vec<_> = candidates
            .iter()
            .filter(|candidate| candidate.kind == CandidateKind::Function)
            .map(|candidate| candidate.label.as_str())
            .collect();
        assert_eq!(labels, ["GETDATE()", "GETUTCDATE()"]);
    }

    #[test]
    fn tsql_dateadd_inserts_parentheses_and_places_the_caret_inside() {
        let sql = "SELECT * FROM dbo.OBOP_ORDER WHERE CREATE_TIME = DATEADD";
        let candidates = complete_with_dialect(sql, &[], false, SqlDialect::TSql);
        let dateadd = candidates
            .iter()
            .find(|candidate| candidate.label == "DATEADD()")
            .expect("DATEADD() is offered");
        assert_eq!(dateadd.kind, CandidateKind::Function);
        assert_eq!(dateadd.insert_text, "DATEADD()");
        assert_eq!(
            dateadd.caret,
            "DATEADD(".len(),
            "a function with arguments leaves the caret inside the parentheses"
        );
        assert_eq!(dateadd.detail, "DATEADD(part, number, date) · T-SQL");
    }

    #[test]
    fn postgres_functions_are_dialect_aware_and_place_the_caret_inside_arguments() {
        let sql = "SELECT DATE_TR";
        let candidates = complete_with_dialect(sql, &[], false, SqlDialect::Postgres);
        let date_trunc = candidates
            .iter()
            .find(|candidate| candidate.label == "DATE_TRUNC()")
            .expect("DATE_TRUNC() is offered");
        assert_eq!(date_trunc.kind, CandidateKind::Function);
        assert_eq!(date_trunc.insert_text, "DATE_TRUNC()");
        assert_eq!(date_trunc.caret, "DATE_TRUNC(".len());
        assert_eq!(date_trunc.detail, "DATE_TRUNC(field, source) · Postgres");
        assert!(
            !candidates
                .iter()
                .any(|candidate| candidate.label == "GETDATE()"),
            "T-SQL-only GETDATE() must not be offered in Postgres"
        );

        let candidates = complete_with_dialect("SELECT NOW", &[], false, SqlDialect::Postgres);
        let now = candidates
            .iter()
            .find(|candidate| candidate.label == "NOW()")
            .expect("NOW() is offered");
        assert_eq!(now.kind, CandidateKind::Function);
        assert_eq!(now.insert_text, "NOW()");
        assert_eq!(now.caret, "NOW()".len());
        assert_eq!(now.detail, "NOW() · Postgres");

        let candidates = complete_with_dialect("SELECT NOW", &[], false, SqlDialect::TSql);
        assert!(
            !candidates
                .iter()
                .any(|candidate| candidate.label == "NOW()"),
            "Postgres-only NOW() must not be offered in T-SQL"
        );
    }

    #[test]
    fn functions_rank_ahead_of_unrelated_tables_in_expression_positions() {
        let tables = vec![
            table("dbo", "GETDATE_LOG", "table"),
            table("dbo", "OBOP_ORDER", "table"),
        ];
        let sql = "SELECT * FROM dbo.OBOP_ORDER WHERE CREATE_TIME = GET";
        let candidates = complete_with_dialect(sql, &tables, false, SqlDialect::TSql);
        let function_position = candidates
            .iter()
            .position(|candidate| candidate.kind == CandidateKind::Function)
            .expect("functions are offered");
        let table_position = candidates
            .iter()
            .position(|candidate| candidate.label == "dbo.GETDATE_LOG")
            .expect("the unrelated table is offered");
        assert!(
            function_position < table_position,
            "matching functions must rank ahead of unrelated table names"
        );
    }

    #[test]
    fn functions_are_never_offered_after_a_dot_qualifier() {
        let candidates =
            complete_with_dialect("SELECT * FROM dbo.GETDA", &[], false, SqlDialect::TSql);
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.kind != CandidateKind::Function),
            "functions are not offered after a schema qualifier"
        );

        let sql = "SELECT o.GETDA FROM dbo.OBOP_ORDER o";
        let caret = "SELECT o.GETDA".len();
        let tables = vec![table("dbo", "OBOP_ORDER", "table")];
        let table_columns = vec![("OBOP_ORDER", vec![column("ID", "int")])];
        let (matched_tables, aliases, columns) =
            matched_sources(sql, caret, &tables, &table_columns);
        let sources = sources_of(&matched_tables, &aliases, &columns);
        let candidates =
            completion_candidates(sql, caret, &tables, &sources, false, SqlDialect::TSql);
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.kind != CandidateKind::Function),
            "functions are not offered after an alias qualifier"
        );
    }

    #[test]
    fn in_string_or_comment_tracks_quotes_and_comments() {
        assert!(!in_string_or_comment("SELECT 1"));
        assert!(in_string_or_comment("SELECT '"));
        assert!(in_string_or_comment("SELECT 'abc"));
        assert!(!in_string_or_comment("SELECT 'abc'"));
        assert!(!in_string_or_comment("SELECT 'it''s'"));
        assert!(in_string_or_comment("SELECT 'a\\'"));
        assert!(!in_string_or_comment("SELECT 'a\\'b'"));
        assert!(in_string_or_comment("-- sel"));
        assert!(in_string_or_comment("SELECT 1 -- sel"));
        assert!(!in_string_or_comment("SELECT '--' "));
        assert!(in_string_or_comment("SELECT \"abc"));
        assert!(!in_string_or_comment("SELECT \"abc\""));
        assert!(!in_string_or_comment("SELECT \"a\"\"b\""));
        assert!(in_string_or_comment("/* abc"));
        assert!(!in_string_or_comment("/* abc */"));
        assert!(in_string_or_comment("/* a /* b */"));
        assert!(!in_string_or_comment("/* a /* b */ */"));
    }

    #[test]
    fn a_comment_or_string_opened_on_an_earlier_line_suppresses_expansion_and_completion() {
        let tables = vec![table("public", "sel_log", "table")];

        assert!(in_string_or_comment("/* comment\nsel"));
        assert!(match_trigger("/* comment\nsel").is_none());
        assert!(complete("/* comment\nsel", &tables, true).is_empty());

        assert!(in_string_or_comment("SELECT 'abc\nsel"));
        assert!(match_trigger("SELECT 'abc\nsel").is_none());
        assert!(complete("SELECT 'abc\nsel", &tables, true).is_empty());

        assert!(!in_string_or_comment("/* comment */\nsel"));
        assert!(match_trigger("/* comment */\nsel").is_some());
        assert!(
            complete("/* comment */\nsel", &tables, true)
                .iter()
                .any(|candidate| candidate.label == "sel")
        );

        assert!(!in_string_or_comment("-- comment\nsel"));
        assert!(match_trigger("-- comment\nsel").is_some());
        assert!(!in_string_or_comment("-- comment\r\nsel"));
        assert!(in_string_or_comment("-- comment"));
    }

    #[test]
    fn highlight_prefix_finds_the_typed_part() {
        assert_eq!(highlight_prefix("sel", "selw"), Some(0..3));
        assert_eq!(highlight_prefix("SEL", "selw"), Some(0..3));
        assert_eq!(highlight_prefix("user_", "auth.user_roles"), Some(5..10));
        assert_eq!(highlight_prefix("", "sel"), None);
        assert_eq!(highlight_prefix("xyz", "sel"), None);
        assert_eq!(highlight_prefix("ş", "şel"), Some(0..2));
    }

    fn column(name: &str, type_name: &str) -> ColumnMeta {
        ColumnMeta {
            name: name.to_string(),
            type_name: Some(type_name.to_string()),
            nullable: None,
        }
    }

    fn matched_sources(
        sql: &str,
        caret: usize,
        loaded_tables: &[TableRef],
        table_columns: &[(&str, Vec<ColumnMeta>)],
    ) -> (Vec<TableRef>, Vec<Option<String>>, Vec<Vec<ColumnMeta>>) {
        let refs = referenced_tables(sql, caret);
        let matched = match_referenced_tables(&refs, loaded_tables);
        let mut tables = Vec::new();
        let mut aliases = Vec::new();
        let mut columns = Vec::new();
        for (table, alias) in matched {
            if let Some((_, data)) = table_columns
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(&table.name))
            {
                tables.push(table);
                aliases.push(alias);
                columns.push(data.clone());
            }
        }
        (tables, aliases, columns)
    }

    fn sources_of<'a>(
        tables: &'a [TableRef],
        aliases: &'a [Option<String>],
        columns: &'a [Vec<ColumnMeta>],
    ) -> Vec<ColumnCandidateSource<'a>> {
        tables
            .iter()
            .enumerate()
            .map(|(index, table)| ColumnCandidateSource {
                table,
                alias: aliases[index].as_deref(),
                columns: &columns[index],
            })
            .collect()
    }

    #[test]
    fn referenced_tables_reads_from_after_clause_keywords() {
        let sql = "SELECT * FROM dbo.OBOP_ORDER ORDER BY ID";
        assert_eq!(
            referenced_tables(sql, sql.len()),
            vec![TableReference {
                schema: Some("dbo".to_string()),
                name: "OBOP_ORDER".to_string(),
                alias: None,
            }],
            "ORDER is a clause keyword, not an alias"
        );

        let sql = "SELECT ORDER_NUM, * FROM dbo.OBOP_ORDER";
        assert_eq!(
            referenced_tables(sql, sql.len()),
            vec![TableReference {
                schema: Some("dbo".to_string()),
                name: "OBOP_ORDER".to_string(),
                alias: None,
            }]
        );

        let sql = "SELECT o. FROM dbo.OBOP_ORDER o";
        assert_eq!(
            referenced_tables(sql, sql.len()),
            vec![TableReference {
                schema: Some("dbo".to_string()),
                name: "OBOP_ORDER".to_string(),
                alias: Some("o".to_string()),
            }]
        );

        let sql = "SELECT * FROM dbo.OBOP_ORDER WHERE ID = 1";
        assert_eq!(
            referenced_tables(sql, sql.len()),
            vec![TableReference {
                schema: Some("dbo".to_string()),
                name: "OBOP_ORDER".to_string(),
                alias: None,
            }],
            "WHERE is not an alias"
        );
    }

    #[test]
    fn referenced_tables_handles_quoted_identifiers_alias_and_join() {
        let sql = "SELECT * FROM [dbo].[OBOP_ORDER] AS o JOIN dbo.OBOP_ITEM i ON o.ID = i.ORDER_ID";
        assert_eq!(
            referenced_tables(sql, sql.len()),
            vec![
                TableReference {
                    schema: Some("dbo".to_string()),
                    name: "OBOP_ORDER".to_string(),
                    alias: Some("o".to_string()),
                },
                TableReference {
                    schema: Some("dbo".to_string()),
                    name: "OBOP_ITEM".to_string(),
                    alias: Some("i".to_string()),
                },
            ]
        );

        let sql = r#"SELECT * FROM "public"."users" u LEFT JOIN "audit"."events" AS e ON u.id = e.user_id"#;
        assert_eq!(
            referenced_tables(sql, sql.len()),
            vec![
                TableReference {
                    schema: Some("public".to_string()),
                    name: "users".to_string(),
                    alias: Some("u".to_string()),
                },
                TableReference {
                    schema: Some("audit".to_string()),
                    name: "events".to_string(),
                    alias: Some("e".to_string()),
                },
            ]
        );
    }

    #[test]
    fn referenced_tables_reads_update_into_and_from_lists_and_respects_statement_bounds() {
        let sql = "UPDATE dbo.OBOP_ORDER SET STATUS = 1 FROM dbo.OBOP_ITEM i WHERE i.ORDER_ID = ID";
        assert_eq!(
            referenced_tables(sql, sql.len()),
            vec![
                TableReference {
                    schema: Some("dbo".to_string()),
                    name: "OBOP_ORDER".to_string(),
                    alias: None,
                },
                TableReference {
                    schema: Some("dbo".to_string()),
                    name: "OBOP_ITEM".to_string(),
                    alias: Some("i".to_string()),
                },
            ]
        );

        let sql = "INSERT INTO dbo.OBOP_ORDER (ID) VALUES (1)";
        assert_eq!(
            referenced_tables(sql, sql.len()),
            vec![TableReference {
                schema: Some("dbo".to_string()),
                name: "OBOP_ORDER".to_string(),
                alias: None,
            }]
        );

        let sql = "SELECT * FROM dbo.OBOP_ORDER o, dbo.OBOP_ITEM i WHERE o.ID = i.ORDER_ID";
        assert_eq!(
            referenced_tables(sql, sql.len()),
            vec![
                TableReference {
                    schema: Some("dbo".to_string()),
                    name: "OBOP_ORDER".to_string(),
                    alias: Some("o".to_string()),
                },
                TableReference {
                    schema: Some("dbo".to_string()),
                    name: "OBOP_ITEM".to_string(),
                    alias: Some("i".to_string()),
                },
            ]
        );

        let sql =
            "SELECT * FROM first; SELECT * FROM dbo.OBOP_ORDER WHERE ID = 1; SELECT * FROM third";
        let second = sql.find("SELECT * FROM dbo").unwrap();
        assert_eq!(
            referenced_tables(sql, second + 5),
            vec![TableReference {
                schema: Some("dbo".to_string()),
                name: "OBOP_ORDER".to_string(),
                alias: None,
            }],
            "only the statement around the caret is read"
        );

        let sql = "SELECT * FROM `order` WHERE note = 'FROM ignored' -- FROM ignored\n";
        assert_eq!(
            referenced_tables(sql, sql.len()),
            vec![TableReference {
                schema: None,
                name: "order".to_string(),
                alias: None,
            }],
            "strings and comments are not scanned for references"
        );
    }

    #[test]
    fn match_referenced_tables_ignores_case_uses_schema_and_deduplicates() {
        let loaded = vec![
            table("public", "users", "table"),
            table("auth", "users", "table"),
            table("dbo", "OBOP_ORDER", "table"),
        ];
        let refs = vec![
            TableReference {
                schema: Some("auth".to_string()),
                name: "users".to_string(),
                alias: Some("u".to_string()),
            },
            TableReference {
                schema: None,
                name: "USERS".to_string(),
                alias: Some("u".to_string()),
            },
            TableReference {
                schema: Some("dbo".to_string()),
                name: "obop_order".to_string(),
                alias: None,
            },
            TableReference {
                schema: Some("dbo".to_string()),
                name: "obop_order".to_string(),
                alias: None,
            },
            TableReference {
                schema: Some("missing".to_string()),
                name: "users".to_string(),
                alias: None,
            },
        ];

        let matched = match_referenced_tables(&refs, &loaded);
        assert_eq!(
            matched,
            vec![
                (table("auth", "users", "table"), Some("u".to_string())),
                (table("public", "users", "table"), Some("u".to_string())),
                (table("dbo", "OBOP_ORDER", "table"), None),
            ]
        );
    }

    #[test]
    fn column_position_ranks_id_above_tables_after_order_by() {
        let sql = "SELECT * FROM dbo.OBOP_ORDER ORDER BY ID";
        let tables = vec![
            table("dbo", "OBOP_ORDER", "table"),
            table("dbo", "IDMA_AUTH_HISTORY", "table"),
        ];
        let table_columns = vec![(
            "OBOP_ORDER",
            vec![column("ID", "int"), column("ORDER_NUM", "varchar")],
        )];

        let (matched_tables, aliases, columns) =
            matched_sources(sql, sql.len(), &tables, &table_columns);
        let sources = sources_of(&matched_tables, &aliases, &columns);
        let candidates =
            completion_candidates(sql, sql.len(), &tables, &sources, false, SqlDialect::TSql);

        assert_eq!(candidates[0].kind, CandidateKind::Column);
        assert_eq!(candidates[0].label, "ID");
        assert_eq!(candidates[0].insert_text, "ID");
        assert_eq!(
            candidates[0].detail, "int",
            "a single referenced table needs no table name in the detail"
        );
        let id_position = candidates
            .iter()
            .position(|candidate| {
                candidate.label == "ID" && candidate.kind == CandidateKind::Column
            })
            .expect("column ID is offered");
        let table_position = candidates
            .iter()
            .position(|candidate| candidate.label == "dbo.IDMA_AUTH_HISTORY")
            .expect("the table is still offered");
        assert!(
            id_position < table_position,
            "column ID must rank above table dbo.IDMA_AUTH_HISTORY"
        );
    }

    #[test]
    fn an_alias_qualifier_only_offers_that_tables_columns() {
        let sql = "SELECT o.OR FROM dbo.OBOP_ORDER o";
        let caret = "SELECT o.OR".len();
        let tables = vec![
            table("dbo", "OBOP_ORDER", "table"),
            table("dbo", "OBOP_ITEM", "table"),
        ];
        let table_columns = vec![
            (
                "OBOP_ORDER",
                vec![column("ID", "int"), column("ORDER_NUM", "varchar")],
            ),
            ("OBOP_ITEM", vec![column("ORDER_ID", "int")]),
        ];

        let (matched_tables, aliases, columns) =
            matched_sources(sql, caret, &tables, &table_columns);
        let sources = sources_of(&matched_tables, &aliases, &columns);
        let candidates =
            completion_candidates(sql, caret, &tables, &sources, false, SqlDialect::TSql);

        assert_eq!(candidates.len(), 1, "{candidates:?}");
        assert_eq!(candidates[0].kind, CandidateKind::Column);
        assert_eq!(candidates[0].label, "ORDER_NUM");
        assert_eq!(
            candidates[0].insert_text, "ORDER_NUM",
            "selecting the column must not repeat the typed o. qualifier"
        );
        assert_eq!(candidates[0].detail, "varchar · OBOP_ORDER");
        assert_eq!(
            format!("SELECT o.{}", candidates[0].insert_text),
            "SELECT o.ORDER_NUM"
        );
    }

    #[test]
    fn caret_before_from_still_uses_the_statements_referenced_tables() {
        let sql = "SELECT OR FROM dbo.OBOP_ORDER";
        let caret = "SELECT OR".len();
        let tables = vec![table("dbo", "OBOP_ORDER", "table")];
        let table_columns = vec![(
            "OBOP_ORDER",
            vec![column("ID", "int"), column("ORDER_NUM", "varchar")],
        )];

        let (matched_tables, aliases, columns) =
            matched_sources(sql, caret, &tables, &table_columns);
        let sources = sources_of(&matched_tables, &aliases, &columns);
        let candidates =
            completion_candidates(sql, caret, &tables, &sources, false, SqlDialect::TSql);

        assert_eq!(candidates[0].kind, CandidateKind::Column);
        assert_eq!(candidates[0].label, "ORDER_NUM");
    }

    #[test]
    fn columns_keep_table_order_are_deduplicated_and_name_their_table_with_joins() {
        let sql = "SELECT * FROM dbo.OBOP_ORDER o JOIN dbo.OBOP_ITEM i ON o.ID = i.ORDER_ID JOIN dbo.OBOP_ORDER x ON o.ID = x.ID ORDER BY ORD";
        let tables = vec![
            table("dbo", "OBOP_ORDER", "table"),
            table("dbo", "OBOP_ITEM", "table"),
        ];
        let table_columns = vec![
            (
                "OBOP_ORDER",
                vec![column("ID", "int"), column("ORDER_NUM", "varchar")],
            ),
            ("OBOP_ITEM", vec![column("ORDER_ID", "int")]),
        ];

        let (matched_tables, aliases, columns) =
            matched_sources(sql, sql.len(), &tables, &table_columns);
        let sources = sources_of(&matched_tables, &aliases, &columns);
        let candidates =
            completion_candidates(sql, sql.len(), &tables, &sources, false, SqlDialect::TSql);

        let labels: Vec<_> = candidates
            .iter()
            .filter(|candidate| candidate.kind == CandidateKind::Column)
            .map(|candidate| candidate.label.as_str())
            .collect();
        assert_eq!(
            labels,
            vec!["ORDER_NUM", "ORDER_ID"],
            "column names are deduplicated and keep declaration order"
        );
        assert_eq!(candidates[0].detail, "varchar · OBOP_ORDER");
        assert_eq!(candidates[1].detail, "int · OBOP_ITEM");

        let id_sql = "SELECT * FROM dbo.OBOP_ORDER o JOIN dbo.OBOP_ORDER x ON o.ID = x.ID WHERE I";
        let (matched_tables, aliases, columns) =
            matched_sources(id_sql, id_sql.len(), &tables, &table_columns);
        let sources = sources_of(&matched_tables, &aliases, &columns);
        let candidates = completion_candidates(
            id_sql,
            id_sql.len(),
            &tables,
            &sources,
            false,
            SqlDialect::TSql,
        );
        let id_columns = candidates
            .iter()
            .filter(|candidate| candidate.kind == CandidateKind::Column && candidate.label == "ID")
            .count();
        assert_eq!(
            id_columns, 1,
            "the same table referenced twice lists ID once"
        );
    }

    #[test]
    fn mysql_completion_uses_backticks_and_its_own_functions() {
        let tables = [TableRef::new("order lines")];
        let insert = |sql: &str| {
            completion_candidates(sql, sql.len(), &tables, &[], false, SqlDialect::MySql)
                .into_iter()
                .find(|candidate| candidate.kind == CandidateKind::Table)
                .map(|candidate| candidate.insert_text)
        };
        assert_eq!(
            insert("SELECT * FROM ord").as_deref(),
            Some("`order lines`")
        );
        assert_eq!(
            insert("SELECT * FROM `ord").as_deref(),
            Some("order lines`")
        );
        // Double quotes delimit strings.
        assert_eq!(insert("SELECT * FROM t WHERE a = \"ord"), None);

        let labels = |prefix: &str, dialect| -> Vec<String> {
            function_candidates(prefix, dialect)
                .into_iter()
                .map(|candidate| candidate.label)
                .collect()
        };
        assert_eq!(labels("group_c", SqlDialect::MySql), ["GROUP_CONCAT()"]);
        assert!(labels("group_c", SqlDialect::Postgres).is_empty());
        assert!(labels("string_agg", SqlDialect::MySql).is_empty());
    }

    #[test]
    fn identifier_quoting_is_dialect_aware() {
        assert_eq!(
            quote_identifier("Conversations", SqlDialect::Postgres),
            "\"Conversations\""
        );
        assert_eq!(
            quote_identifier("CreatedAt", SqlDialect::Postgres),
            "\"CreatedAt\""
        );
        assert_eq!(
            quote_identifier("UserId", SqlDialect::Postgres),
            "\"UserId\""
        );
        assert_eq!(quote_identifier("users", SqlDialect::Postgres), "users");
        assert_eq!(quote_identifier("public", SqlDialect::Postgres), "public");
        assert_eq!(quote_identifier("_id", SqlDialect::Postgres), "_id");
        assert_eq!(quote_identifier("a\"b", SqlDialect::Postgres), "\"a\"\"b\"");
        assert_eq!(
            quote_qualified_identifier("public.users", SqlDialect::Postgres),
            "public.users"
        );

        assert_eq!(
            quote_identifier("OBOP_ORDER", SqlDialect::TSql),
            "OBOP_ORDER"
        );
        assert_eq!(quote_identifier("ID", SqlDialect::TSql), "ID");
        assert_eq!(quote_identifier("dbo", SqlDialect::TSql), "dbo");
        assert_eq!(
            quote_identifier("Order Details", SqlDialect::TSql),
            "[Order Details]"
        );
        assert_eq!(quote_identifier("we]ird", SqlDialect::TSql), "[we]]ird]");
        assert_eq!(quote_identifier("Orders", SqlDialect::MySql), "Orders");
        assert_eq!(quote_identifier("we`ird", SqlDialect::MySql), "`we``ird`");
        assert_eq!(quote_identifier("Orders", SqlDialect::ClickHouse), "Orders");
        assert_eq!(
            quote_identifier("we`ird", SqlDialect::ClickHouse),
            "`we``ird`"
        );
        assert_eq!(
            quote_qualified_identifier("dbo.OBOP_ORDER", SqlDialect::TSql),
            "dbo.OBOP_ORDER"
        );
    }

    #[test]
    fn clickhouse_candidates_accept_backticks_and_double_quotes() {
        let tables = vec![table("analytics", "Events", "table")];
        let candidates =
            complete_with_dialect("SELECT * FROM Ev", &tables, false, SqlDialect::ClickHouse);
        assert_eq!(candidates[0].kind, CandidateKind::Table);
        assert_eq!(candidates[0].label, "analytics.Events");
        assert_eq!(candidates[0].insert_text, "analytics.Events");

        let sql = "SELECT * FROM `Ev";
        let candidates =
            completion_candidates(sql, sql.len(), &tables, &[], false, SqlDialect::ClickHouse);
        assert_eq!(candidates[0].insert_text, "Events`");

        assert_eq!(
            open_identifier_quote("SELECT * FROM `Ev", SqlDialect::ClickHouse),
            Some('`')
        );
        assert_eq!(
            open_identifier_quote("SELECT * FROM \"Ev", SqlDialect::ClickHouse),
            Some('"')
        );
        assert_eq!(
            open_identifier_quote("SELECT 1 # `Ev", SqlDialect::ClickHouse),
            None
        );
    }

    #[test]
    fn postgres_candidates_quote_mixed_case_tables_and_columns() {
        let tables = vec![table("public", "Conversations", "table")];
        let candidates =
            complete_with_dialect("SELECT * FROM Con", &tables, false, SqlDialect::Postgres);
        assert_eq!(candidates[0].kind, CandidateKind::Table);
        assert_eq!(candidates[0].label, "Conversations");
        assert_eq!(candidates[0].insert_text, "\"Conversations\"");
        assert_eq!(candidates[0].caret, "\"Conversations\"".len());

        let sql = "SELECT Cre FROM public.Conversations";
        let caret = "SELECT Cre".len();
        let table_columns = vec![("Conversations", vec![column("CreatedAt", "timestamp")])];
        let (matched_tables, aliases, columns) =
            matched_sources(sql, caret, &tables, &table_columns);
        let sources = sources_of(&matched_tables, &aliases, &columns);
        let candidates =
            completion_candidates(sql, caret, &tables, &sources, false, SqlDialect::Postgres);
        assert_eq!(candidates[0].kind, CandidateKind::Column);
        assert_eq!(candidates[0].label, "CreatedAt");
        assert_eq!(candidates[0].insert_text, "\"CreatedAt\"");
    }

    #[test]
    fn tsql_candidates_keep_word_identifiers_unquoted() {
        let tables = vec![table("dbo", "OBOP_ORDER", "table")];
        let candidates =
            complete_with_dialect("SELECT * FROM OB", &tables, false, SqlDialect::TSql);
        assert_eq!(candidates[0].kind, CandidateKind::Table);
        assert_eq!(candidates[0].label, "dbo.OBOP_ORDER");
        assert_eq!(candidates[0].insert_text, "dbo.OBOP_ORDER");

        let sql = "SELECT OR FROM dbo.OBOP_ORDER";
        let caret = "SELECT OR".len();
        let table_columns = vec![("OBOP_ORDER", vec![column("ORDER_NUM", "varchar")])];
        let (matched_tables, aliases, columns) =
            matched_sources(sql, caret, &tables, &table_columns);
        let sources = sources_of(&matched_tables, &aliases, &columns);
        let candidates =
            completion_candidates(sql, caret, &tables, &sources, false, SqlDialect::TSql);
        assert_eq!(candidates[0].kind, CandidateKind::Column);
        assert_eq!(candidates[0].label, "ORDER_NUM");
        assert_eq!(candidates[0].insert_text, "ORDER_NUM");

        let tables = vec![table("public", "Order Details", "view")];
        let candidates =
            complete_with_dialect("SELECT * FROM Ord", &tables, false, SqlDialect::TSql);
        let candidate = candidates
            .iter()
            .find(|candidate| candidate.label == "Order Details")
            .expect("Order Details is offered");
        assert_eq!(candidate.insert_text, "[Order Details]");
    }

    #[test]
    fn an_already_typed_opening_quote_is_not_doubled() {
        let tables = vec![table("public", "Conversations", "table")];
        let sql = "SELECT * FROM \"Con";
        let candidates = complete_with_dialect(sql, &tables, false, SqlDialect::Postgres);
        assert_eq!(candidates[0].label, "Conversations");
        assert_eq!(candidates[0].insert_text, "Conversations\"");

        let sql = "SELECT * FROM \"Con\"";
        let caret = "SELECT * FROM \"Con".len();
        let candidates =
            completion_candidates(sql, caret, &tables, &[], false, SqlDialect::Postgres);
        assert_eq!(candidates[0].insert_text, "Conversations");

        let tables = vec![table("dbo", "OBOP_ORDER", "table")];
        let candidates =
            complete_with_dialect("SELECT * FROM [OBOP", &tables, false, SqlDialect::TSql);
        assert_eq!(candidates[0].label, "dbo.OBOP_ORDER");
        assert_eq!(candidates[0].insert_text, "OBOP_ORDER]");

        let tables = vec![table("public", "Conversations", "table")];
        let table_columns = vec![("Conversations", vec![column("CreatedAt", "timestamp")])];
        let sql = "SELECT \"Cre";
        let tables_and_columns = (tables, table_columns);
        let sources = vec![ColumnCandidateSource {
            table: &tables_and_columns.0[0],
            alias: None,
            columns: &tables_and_columns.1[0].1,
        }];
        let candidates = completion_candidates(
            sql,
            sql.len(),
            &tables_and_columns.0,
            &sources,
            false,
            SqlDialect::Postgres,
        );
        let candidate = candidates
            .iter()
            .find(|candidate| candidate.label == "CreatedAt")
            .expect("CreatedAt column is offered inside an open quote");
        assert_eq!(candidate.insert_text, "CreatedAt\"");
    }
}
