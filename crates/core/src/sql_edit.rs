//! Inline cell editing model, SQL gate, batch validation and UPDATE builder.
//!
//! The UI only ever talks to providers through the types defined here. Providers populate
//! [`EditTarget`] metadata from their catalogs, the UI builds an [`EditBatch`], and providers turn
//! each row into a parameterized `UPDATE` statement with [`build_update`].

use std::ops::Range;
use std::sync::Arc;

use crate::clickhouse_lex::{ClickHouseSpanKind, scan_clickhouse_span};
use crate::error::{CoreError, CoreResult};
use crate::mysql_lex::{MySqlSpanKind, scan_mysql_span};
use crate::provider::CellValue;
use crate::sql_guard::{Dialect, ensure_read_only_dialect};
use crate::sql_util::{quote_clickhouse_ident, quote_ident, quote_mysql_ident, quote_tsql_ident};

/// Coarse value classification used to choose safe SQL rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueClass {
    /// Character / text-like types.
    Text,
    /// Integer types.
    Integer,
    /// Exact decimal / numeric types.
    Decimal,
    /// Floating point types.
    Float,
    /// Boolean types.
    Bool,
    /// UUID / uniqueidentifier types.
    Uuid,
    /// Date and time types.
    Temporal,
    /// JSON / JSONB types.
    Json,
    /// Any other type that is not covered by the specific classes.
    Other,
}

/// Metadata for one editable base column in a result set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditColumn {
    /// Base column name (never the result alias).
    pub name: String,
    /// Full server type name, for example `"varchar(50)"`, `"uuid"`, `"timestamptz"`.
    pub sql_type: String,
    /// Coarse type class used for validation and rendering.
    pub class: ValueClass,
    /// Whether the column accepts `NULL`.
    pub nullable: bool,
    /// `Ok(())` when the column may be edited, otherwise the reason it is read-only.
    pub editable: Result<(), String>,
    /// Whether the old value may be included in `WHERE` for optimistic concurrency.
    pub comparable: bool,
}

/// Table / result-column metadata required to edit a result set inline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditTarget {
    /// SQL dialect of the provider that produced this target.
    pub dialect: Dialect,
    /// MSSQL `DB_NAME()` when known.
    pub database: Option<String>,
    /// Table schema.
    pub schema: String,
    /// Base table name.
    pub table: String,
    /// Per result column metadata; index is the result column index. Expressions map to `None`.
    pub columns: Vec<Option<EditColumn>>,
    /// Result column indices covering the full primary key, in key order.
    pub key: Vec<usize>,
}

/// Whether a query result supports inline editing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Editability {
    /// Not resolved (the default for providers / queries that did not ask for edit metadata).
    #[default]
    Unknown,
    /// Inline editing is not available, with a human readable reason.
    Unavailable(String),
    /// Inline editing is available for the described table.
    Editable(Arc<EditTarget>),
}

/// A value submitted for an edited cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditValue {
    /// SQL `NULL`.
    Null,
    /// Text representation of the new value.
    Text(Arc<str>),
}

/// One edited cell in a result row.
#[derive(Debug, Clone, PartialEq)]
pub struct CellEdit {
    /// Result column index being edited.
    pub col: usize,
    /// Value displayed before the edit; used for optimistic concurrency.
    pub old: CellValue,
    /// Replacement value.
    pub new: EditValue,
}

/// All edits for one result row.
#[derive(Debug, Clone, PartialEq)]
pub struct RowEdit {
    /// Key values aligned with [`EditTarget::key`].
    pub key: Vec<CellValue>,
    /// Cell edits applied to this row.
    pub cells: Vec<CellEdit>,
}

/// A batch of row edits targeting one table.
#[derive(Debug, Clone, PartialEq)]
pub struct EditBatch {
    /// Resolved target metadata.
    pub target: Arc<EditTarget>,
    /// Rows to update.
    pub rows: Vec<RowEdit>,
    /// Whether the batch must be rejected because editing is disabled.
    pub read_only: bool,
}

/// Values read back after the edits were applied.
#[derive(Debug, Clone, PartialEq)]
pub struct EditOutcome {
    /// Read-back values aligned to `batch.rows[i].cells[j]`.
    pub rows: Vec<Vec<CellValue>>,
}

/// Parsed three-part table reference from a single-table `SELECT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTable {
    /// Optional database/catalog part.
    pub database: Option<String>,
    /// Optional schema part.
    pub schema: Option<String>,
    /// Table name.
    pub table: String,
}

/// Tokens produced by the dedicated gate tokenizer.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    QuotedIdent(String),
    Literal,
    Number(String),
    Punct(char),
}

impl Token {
    fn is_kw(&self, keyword: &str) -> bool {
        matches!(self, Self::Word(word) if word.eq_ignore_ascii_case(keyword))
    }

    fn is_punct(&self, expected: char) -> bool {
        matches!(self, Self::Punct(ch) if *ch == expected)
    }
}

/// One token together with the byte range it occupies in the input SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SpannedToken {
    token: Token,
    span: Range<usize>,
}

impl SpannedToken {
    fn is_kw(&self, keyword: &str) -> bool {
        self.token.is_kw(keyword)
    }

    fn is_punct(&self, expected: char) -> bool {
        self.token.is_punct(expected)
    }
}

fn tokenize_gate_sql(sql: &str, dialect: Dialect) -> Result<Vec<SpannedToken>, String> {
    let mut chars = Vec::new();
    let mut offsets = Vec::new();
    for (offset, character) in sql.char_indices() {
        offsets.push(offset);
        chars.push(character);
    }
    offsets.push(sql.len());
    let mut tokens = Vec::new();
    let mut index = 0usize;

    while index < chars.len() {
        let current = chars[index];

        if current.is_whitespace() {
            index += 1;
            continue;
        }

        if dialect == Dialect::ClickHouse
            && let Some(span) = scan_clickhouse_span(sql.as_bytes(), offsets[index])
        {
            let start = offsets[index];
            if !span.closed {
                return Err("unterminated string, identifier or comment".to_string());
            }
            if span.ambiguous {
                return Err("nested block comments are not supported".to_string());
            }
            let token = match span.kind {
                ClickHouseSpanKind::String => Some(Token::Literal),
                ClickHouseSpanKind::QuotedIdent => Some(Token::QuotedIdent(
                    sql[start + 1..span.end - 1]
                        .replace("``", "`")
                        .replace("\"\"", "\""),
                )),
                ClickHouseSpanKind::Comment => None,
            };
            if let Some(token) = token {
                tokens.push(SpannedToken {
                    token,
                    span: start..span.end,
                });
            }
            index = offsets.partition_point(|offset| *offset < span.end);
            continue;
        }

        if dialect == Dialect::MySql
            && let Some(span) = scan_mysql_span(sql.as_bytes(), offsets[index])
        {
            let start = offsets[index];
            if span.kind == MySqlSpanKind::ExecutableComment {
                return Err("executable comments are not supported".to_string());
            }
            if !span.closed {
                return Err(match span.kind {
                    MySqlSpanKind::String => "unterminated string literal".to_string(),
                    MySqlSpanKind::QuotedIdent => "unterminated quoted identifier".to_string(),
                    _ => "unterminated block comment".to_string(),
                });
            }
            if span.ambiguous {
                return Err("backslash-escaped quotes are not supported".to_string());
            }
            let token = match span.kind {
                MySqlSpanKind::String => Some(Token::Literal),
                MySqlSpanKind::QuotedIdent => Some(Token::QuotedIdent(
                    sql[start + 1..span.end - 1].replace("``", "`"),
                )),
                _ => None,
            };
            if let Some(token) = token {
                tokens.push(SpannedToken {
                    token,
                    span: start..span.end,
                });
            }
            index = offsets.partition_point(|offset| *offset < span.end);
            continue;
        }

        // MySQL comments were handled above; a remaining `--` is two minus signs.
        if dialect != Dialect::MySql && current == '-' && chars.get(index + 1) == Some(&'-') {
            index += 2;
            while index < chars.len() && chars[index] != '\n' && chars[index] != '\r' {
                index += 1;
            }
            continue;
        }

        if current == '/' && chars.get(index + 1) == Some(&'*') {
            index += 2;
            let mut depth = 1usize;
            while index < chars.len() && depth > 0 {
                if chars[index] == '/' && chars.get(index + 1) == Some(&'*') {
                    depth += 1;
                    index += 2;
                } else if chars[index] == '*' && chars.get(index + 1) == Some(&'/') {
                    depth -= 1;
                    index += 2;
                } else {
                    index += 1;
                }
            }
            if depth > 0 {
                return Err("unterminated block comment".to_string());
            }
            continue;
        }

        if current == '\'' {
            let start = index;
            index += 1;
            let mut closed = false;
            while index < chars.len() {
                match chars[index] {
                    '\\' => {
                        return Err(
                            "backslash escapes in string literals are not supported".to_string()
                        );
                    }
                    '\'' => {
                        if chars.get(index + 1) == Some(&'\'') {
                            index += 2;
                        } else {
                            index += 1;
                            closed = true;
                            break;
                        }
                    }
                    _ => index += 1,
                }
            }
            if !closed {
                return Err("unterminated string literal".to_string());
            }
            tokens.push(SpannedToken {
                token: Token::Literal,
                span: offsets[start]..offsets[index],
            });
            continue;
        }

        if current == '"' || (dialect == Dialect::TSql && current == '[') {
            let start = index;
            let closing = if current == '"' { '"' } else { ']' };
            index += 1;
            let mut identifier = String::new();
            let mut closed = false;
            while index < chars.len() {
                let character = chars[index];
                if character == closing {
                    if chars.get(index + 1) == Some(&closing) {
                        identifier.push(closing);
                        index += 2;
                    } else {
                        index += 1;
                        closed = true;
                        break;
                    }
                } else {
                    identifier.push(character);
                    index += 1;
                }
            }
            if !closed {
                return Err(if closing == '"' {
                    "unterminated quoted identifier".to_string()
                } else {
                    "unterminated bracketed identifier".to_string()
                });
            }
            tokens.push(SpannedToken {
                token: Token::QuotedIdent(identifier),
                span: offsets[start]..offsets[index],
            });
            continue;
        }

        if current.is_alphabetic() || current == '_' {
            let start = index;
            index += 1;
            while index < chars.len()
                && (chars[index].is_alphanumeric() || matches!(chars[index], '_' | '$'))
            {
                index += 1;
            }
            tokens.push(SpannedToken {
                token: Token::Word(chars[start..index].iter().collect()),
                span: offsets[start]..offsets[index],
            });
            continue;
        }

        if current.is_ascii_digit() {
            let start = index;
            index += 1;
            while index < chars.len() && chars[index].is_ascii_digit() {
                index += 1;
            }
            tokens.push(SpannedToken {
                token: Token::Number(chars[start..index].iter().collect()),
                span: offsets[start]..offsets[index],
            });
            continue;
        }

        let start = index;
        index += 1;
        tokens.push(SpannedToken {
            token: Token::Punct(current),
            span: offsets[start]..offsets[index],
        });
    }

    Ok(tokens)
}

fn is_clause_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "WHERE"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "FETCH"
            | "GROUP"
            | "HAVING"
            | "WINDOW"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "FOR"
            | "JOIN"
            | "APPLY"
            | "PIVOT"
            | "UNPIVOT"
            | "INTO"
            | "SELECT"
            | "FROM"
            | "WITH"
            | "GO"
            | "VALUES"
            | "SET"
            | "RETURNING"
    )
}

fn is_non_alias_keyword(word: &str) -> bool {
    is_clause_keyword(word)
        || matches!(
            word.to_ascii_uppercase().as_str(),
            "AS" | "ON"
                | "USING"
                | "CROSS"
                | "INNER"
                | "LEFT"
                | "RIGHT"
                | "FULL"
                | "OUTER"
                | "NATURAL"
        )
}

fn take_identifier(
    tokens: &[SpannedToken],
    index: usize,
    what: &str,
    fold_bare: bool,
) -> Result<(String, usize), String> {
    match tokens.get(index).map(|token| &token.token) {
        Some(Token::QuotedIdent(identifier)) if !identifier.is_empty() => {
            Ok((identifier.clone(), index + 1))
        }
        Some(Token::Word(word))
            if !word.is_empty() && !is_clause_keyword(word) && !word.eq_ignore_ascii_case("AS") =>
        {
            let value = if fold_bare {
                word.to_ascii_lowercase()
            } else {
                word.clone()
            };
            Ok((value, index + 1))
        }
        _ => Err(format!("expected {what}")),
    }
}

fn scan_clause_body(
    tokens: &[SpannedToken],
    start: usize,
    boundaries: &[&str],
) -> Result<(usize, bool), String> {
    let mut index = start;
    let mut depth = 0usize;

    while index < tokens.len() {
        match &tokens[index].token {
            Token::Punct('(') => {
                depth += 1;
                index += 1;
            }
            Token::Punct(')') => {
                if depth == 0 {
                    return Err("unbalanced parentheses".to_string());
                }
                depth -= 1;
                index += 1;
            }
            Token::Punct(';') => {
                return Err("only a single statement is supported".to_string());
            }
            Token::Word(word) if depth == 0 && is_clause_keyword(word) => {
                if boundaries
                    .iter()
                    .any(|boundary| word.eq_ignore_ascii_case(boundary))
                {
                    break;
                }
                return Err(format!("unsupported or misplaced clause {word}"));
            }
            _ => index += 1,
        }
    }

    if depth != 0 {
        return Err("unbalanced parentheses".to_string());
    }

    Ok((index, index > start))
}

/// Whether `tokens` is a plain projection of `*` or bare/dotted column names.
fn is_plain_projection(tokens: &[SpannedToken]) -> bool {
    if tokens.is_empty() {
        return false;
    }
    let mut index = 0usize;
    loop {
        match tokens.get(index).map(|token| &token.token) {
            Some(Token::Word(_)) | Some(Token::QuotedIdent(_)) => {
                index += 1;
                while tokens.get(index).is_some_and(|token| token.is_punct('.')) {
                    index += 1;
                    match tokens.get(index).map(|token| &token.token) {
                        Some(Token::Word(_)) | Some(Token::QuotedIdent(_)) => {
                            index += 1;
                        }
                        Some(Token::Punct('*')) => {
                            index += 1;
                            break;
                        }
                        _ => return false,
                    }
                }
            }
            Some(Token::Punct('*')) => {
                index += 1;
            }
            _ => return false,
        }
        if index == tokens.len() {
            return true;
        }
        if !tokens[index].is_punct(',') {
            return false;
        }
        index += 1;
        if index == tokens.len() {
            return false;
        }
    }
}

/// Parsed single-table `SELECT` with byte offsets used to splice filter predicates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleTableQuery {
    /// Target table parsed from the `FROM` clause.
    pub table: ParsedTable,
    /// Whether the select list is plain `*` or bare/dotted column names without expressions.
    pub plain_projection: bool,
    insert_at: usize,
    where_body: Option<Range<usize>>,
}

/// Parses a fail-closed allow-listed single-table `SELECT` and records splice offsets.
pub fn parse_single_table_query(sql: &str, dialect: Dialect) -> Result<SingleTableQuery, String> {
    if dialect == Dialect::ClickHouse {
        return Err("inline editing is not supported for ClickHouse".to_string());
    }
    let mut tokens = tokenize_gate_sql(sql, dialect)?;
    if tokens.is_empty() {
        return Err("query is empty".to_string());
    }
    if tokens.iter().any(|token| token.is_kw("GO")) {
        return Err("GO batch separators are not supported".to_string());
    }

    let semicolons: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter_map(|(index, token)| token.is_punct(';').then_some(index))
        .collect();
    if let Some(&position) = semicolons.first() {
        if semicolons.len() > 1 || position != tokens.len() - 1 || position == 0 {
            return Err("only a single statement is supported".to_string());
        }
        tokens.pop();
    }

    if !tokens.first().is_some_and(|token| token.is_kw("SELECT")) {
        return Err("statement must start with SELECT".to_string());
    }

    let mut index = 1usize;
    if tokens.get(index).is_some_and(|token| token.is_kw("TOP")) {
        if dialect != Dialect::TSql {
            return Err("TOP is only supported for SQL Server".to_string());
        }
        index += 1;
        if tokens.get(index).is_some_and(|token| token.is_punct('(')) {
            index += 1;
            match tokens.get(index).map(|token| &token.token) {
                Some(Token::Number(_)) => index += 1,
                _ => return Err("TOP requires an integer row count".to_string()),
            }
            if !tokens.get(index).is_some_and(|token| token.is_punct(')')) {
                return Err("TOP requires a closing parenthesis".to_string());
            }
            index += 1;
        } else {
            match tokens.get(index).map(|token| &token.token) {
                Some(Token::Number(_)) => index += 1,
                _ => return Err("TOP requires an integer row count".to_string()),
            }
        }
    }

    let select_start = index;
    let mut depth = 0usize;
    let mut from_index = None;
    while index < tokens.len() {
        match &tokens[index].token {
            Token::Punct('(') => {
                depth += 1;
                index += 1;
            }
            Token::Punct(')') => {
                if depth == 0 {
                    return Err("unbalanced parentheses".to_string());
                }
                depth -= 1;
                index += 1;
            }
            Token::Word(word) if word.eq_ignore_ascii_case("FROM") && depth == 0 => {
                from_index = Some(index);
                break;
            }
            Token::Word(word) => {
                if word.eq_ignore_ascii_case("SELECT") {
                    return Err("subqueries in the select list are not supported".to_string());
                }
                if word.eq_ignore_ascii_case("DISTINCT") {
                    return Err("SELECT DISTINCT is not supported".to_string());
                }
                if word.eq_ignore_ascii_case("INTO") {
                    return Err("SELECT INTO is not allowed".to_string());
                }
                if depth == 0
                    && matches!(
                        word.to_ascii_uppercase().as_str(),
                        "WHERE"
                            | "GROUP"
                            | "HAVING"
                            | "ORDER"
                            | "LIMIT"
                            | "OFFSET"
                            | "FETCH"
                            | "WINDOW"
                            | "UNION"
                            | "INTERSECT"
                            | "EXCEPT"
                            | "FOR"
                            | "JOIN"
                            | "APPLY"
                            | "PIVOT"
                            | "UNPIVOT"
                    )
                {
                    return Err(format!("unexpected {word} in select list"));
                }
                index += 1;
            }
            _ => index += 1,
        }
    }

    if depth != 0 {
        return Err("unbalanced parentheses".to_string());
    }
    let Some(from_index) = from_index else {
        return Err("query must have a FROM clause".to_string());
    };
    if from_index == select_start {
        return Err("select list must not be empty".to_string());
    }
    let plain_projection = is_plain_projection(&tokens[select_start..from_index]);

    let fold_bare = dialect == Dialect::Postgres;
    let mut cursor = from_index + 1;
    let mut parts = Vec::new();
    let (first, next) = take_identifier(&tokens, cursor, "table name", fold_bare)?;
    parts.push(first);
    cursor = next;
    while tokens.get(cursor).is_some_and(|token| token.is_punct('.')) {
        if parts.len() >= 3 {
            return Err("table name has too many parts".to_string());
        }
        cursor += 1;
        let (part, next) = take_identifier(&tokens, cursor, "table name part", fold_bare)?;
        parts.push(part);
        cursor = next;
    }

    let (database, schema, table) = match parts.as_slice() {
        [table] => (None, None, table.clone()),
        [schema, table] => (None, Some(schema.clone()), table.clone()),
        [database, schema, table] => (Some(database.clone()), Some(schema.clone()), table.clone()),
        _ => return Err("table name has too many parts".to_string()),
    };

    let mut insert_at = tokens[cursor - 1].span.end;
    if cursor < tokens.len() {
        if tokens[cursor].is_kw("AS") {
            cursor += 1;
            let (_, next) = take_identifier(&tokens, cursor, "table alias", false)?;
            insert_at = tokens[next - 1].span.end;
            cursor = next;
        } else if let Some(token) = tokens.get(cursor) {
            match &token.token {
                Token::QuotedIdent(_) => {
                    insert_at = token.span.end;
                    cursor += 1;
                }
                Token::Word(word)
                    if !word.eq_ignore_ascii_case("AS") && !is_non_alias_keyword(word) =>
                {
                    insert_at = token.span.end;
                    cursor += 1;
                }
                _ => {}
            }
        }
    }

    let mut seen_where = false;
    let mut seen_order = false;
    let mut seen_limit = false;
    let mut seen_offset = false;
    let mut seen_fetch = false;
    let mut where_body = None;

    while cursor < tokens.len() {
        let Token::Word(word) = &tokens[cursor].token else {
            return Err("unexpected token after table".to_string());
        };

        if word.eq_ignore_ascii_case("WHERE") {
            if seen_where || seen_order || seen_limit || seen_offset || seen_fetch {
                return Err("WHERE clause is duplicated or out of order".to_string());
            }
            seen_where = true;
            cursor += 1;
            let body_start_index = cursor;
            let (next, nonempty) =
                scan_clause_body(&tokens, cursor, &["ORDER", "LIMIT", "OFFSET", "FETCH"])?;
            if !nonempty {
                return Err("WHERE clause must not be empty".to_string());
            }
            where_body = Some(tokens[body_start_index].span.start..tokens[next - 1].span.end);
            cursor = next;
        } else if word.eq_ignore_ascii_case("ORDER") {
            if seen_order || seen_limit || seen_offset || seen_fetch {
                return Err("ORDER BY clause is duplicated or out of order".to_string());
            }
            if !tokens
                .get(cursor + 1)
                .is_some_and(|token| token.is_kw("BY"))
            {
                return Err("ORDER must be followed by BY".to_string());
            }
            seen_order = true;
            cursor += 2;
            let (next, nonempty) =
                scan_clause_body(&tokens, cursor, &["LIMIT", "OFFSET", "FETCH"])?;
            if !nonempty {
                return Err("ORDER BY clause must not be empty".to_string());
            }
            cursor = next;
        } else if word.eq_ignore_ascii_case("LIMIT") {
            if seen_limit || seen_fetch {
                return Err("LIMIT clause is duplicated or out of order".to_string());
            }
            seen_limit = true;
            cursor += 1;
            let (next, nonempty) = scan_clause_body(&tokens, cursor, &["OFFSET", "FETCH"])?;
            if !nonempty {
                return Err("LIMIT clause must not be empty".to_string());
            }
            cursor = next;
        } else if word.eq_ignore_ascii_case("OFFSET") {
            if seen_offset || seen_fetch {
                return Err("OFFSET clause is duplicated or out of order".to_string());
            }
            seen_offset = true;
            cursor += 1;
            let (next, nonempty) = scan_clause_body(&tokens, cursor, &["LIMIT", "FETCH"])?;
            if !nonempty {
                return Err("OFFSET clause must not be empty".to_string());
            }
            cursor = next;
        } else if word.eq_ignore_ascii_case("FETCH") {
            if seen_fetch {
                return Err("FETCH clause is duplicated".to_string());
            }
            seen_fetch = true;
            cursor += 1;
            let (next, nonempty) = scan_clause_body(&tokens, cursor, &[])?;
            if !nonempty {
                return Err("FETCH clause must not be empty".to_string());
            }
            cursor = next;
        } else {
            return Err(format!("unexpected token {word} after table"));
        }
    }

    Ok(SingleTableQuery {
        table: ParsedTable {
            database,
            schema,
            table,
        },
        plain_projection,
        insert_at,
        where_body,
    })
}

/// Parses a fail-closed allow-listed single-table `SELECT` statement.
///
/// Only a plain single statement of the form
/// `SELECT [TOP (n) | TOP n] <select-list> FROM <table> [[AS] alias] [WHERE ...] [ORDER BY ...]
/// [LIMIT ...] [OFFSET ...] [FETCH ...]` is accepted. Comments are ignored, quoted identifiers
/// are preserved, and quotes/comments are validated; everything else is rejected with a reason
/// suitable for [`Editability::Unavailable`].
pub fn single_table_select(sql: &str, dialect: Dialect) -> Result<ParsedTable, String> {
    parse_single_table_query(sql, dialect).map(|query| query.table)
}

/// Combines an existing single-table `SELECT` with an additional filter predicate.
///
/// The filter is validated on its own before splicing: it must be a non-empty boolean
/// expression with balanced parentheses, no statement separator (`;` or `GO`) and, for
/// PostgreSQL, no `$` token. The composed statement must still pass both the read-only guard
/// and the single-table `SELECT` gate.
pub fn compose_filter(base_sql: &str, expr: &str, dialect: Dialect) -> CoreResult<String> {
    let tokens = tokenize_gate_sql(expr, dialect)
        .map_err(|reason| CoreError::Query(format!("invalid filter expression: {reason}")))?;
    if tokens.is_empty() {
        return Err(CoreError::Query(
            "filter expression must not be empty".to_string(),
        ));
    }
    let mut depth = 0isize;
    for token in &tokens {
        match &token.token {
            Token::Punct(';') => {
                return Err(CoreError::Query(
                    "filter expression must not contain ';'".to_string(),
                ));
            }
            Token::Word(word) if word.eq_ignore_ascii_case("GO") => {
                return Err(CoreError::Query(
                    "filter expression must not contain GO".to_string(),
                ));
            }
            Token::Punct('$') if dialect == Dialect::Postgres => {
                return Err(CoreError::Query(
                    "filter expression must not contain '$'".to_string(),
                ));
            }
            Token::Punct('(') => depth += 1,
            Token::Punct(')') => {
                depth -= 1;
                if depth < 0 {
                    return Err(CoreError::Query(
                        "filter expression has unbalanced parentheses".to_string(),
                    ));
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err(CoreError::Query(
            "filter expression has unbalanced parentheses".to_string(),
        ));
    }

    let query = parse_single_table_query(base_sql, dialect)
        .map_err(|reason| CoreError::ReadOnlyViolation(format!("cannot apply filter: {reason}")))?;
    let expr = expr.trim();
    let mut composed = String::with_capacity(base_sql.len() + expr.len() + 32);
    if let Some(range) = &query.where_body {
        composed.push_str(&base_sql[..range.start]);
        composed.push_str("(\n");
        composed.push_str(&base_sql[range.clone()]);
        composed.push_str("\n) AND (\n");
        composed.push_str(expr);
        composed.push_str("\n)");
        composed.push_str(&base_sql[range.end..]);
    } else {
        composed.push_str(&base_sql[..query.insert_at]);
        composed.push_str(" WHERE (\n");
        composed.push_str(expr);
        composed.push_str("\n)");
        composed.push_str(&base_sql[query.insert_at..]);
    }

    ensure_read_only_dialect(&composed, dialect)?;
    single_table_select(&composed, dialect).map_err(CoreError::ReadOnlyViolation)?;
    Ok(composed)
}

/// Builds the SQL predicate matching one table row by its key columns.
///
/// Text and other string values are rendered as dialect literals (with locale-independent
/// conversions for T-SQL temporal types); `NULL` and binary key values are rejected.
pub fn key_predicate(
    pairs: &[(&str, &str, &CellValue)],
    dialect: Dialect,
) -> Result<String, String> {
    if dialect == Dialect::ClickHouse {
        return Err("inline editing is not supported for ClickHouse".to_string());
    }
    let mut predicates = Vec::with_capacity(pairs.len());
    for (column, sql_type, value) in pairs {
        let literal = match value {
            CellValue::Int(value) => value.to_string(),
            CellValue::Bool(value) => match dialect {
                Dialect::Postgres => {
                    if *value {
                        "'true'".to_string()
                    } else {
                        "'false'".to_string()
                    }
                }
                Dialect::TSql | Dialect::MySql | Dialect::ClickHouse => {
                    if *value {
                        "1".to_string()
                    } else {
                        "0".to_string()
                    }
                }
            },
            CellValue::Float(value) => {
                if !value.is_finite() {
                    return Err(
                        "non-finite floating point key values are not supported".to_string()
                    );
                }
                value.to_string()
            }
            CellValue::Text(text) | CellValue::Other(text) => {
                if text.contains('\\') || text.contains('\0') {
                    return Err("key text must not contain backslash or NUL characters".to_string());
                }
                match dialect {
                    Dialect::Postgres => pg_literal(text),
                    Dialect::TSql => {
                        let literal = tsql_literal(text);
                        if mssql_builtin_type(sql_type).is_some() {
                            mssql_convert_expression(sql_type, &literal)
                        } else {
                            literal
                        }
                    }
                    Dialect::MySql => match exact_mysql_number(sql_type, text) {
                        Some(number) => number.to_string(),
                        None => mysql_literal(text),
                    },
                    Dialect::ClickHouse => pg_literal(text),
                }
            }
            CellValue::Null => return Err("NULL key values are not supported".to_string()),
            CellValue::Bytes(_) => return Err("binary key values are not supported".to_string()),
        };
        predicates.push(format!("{} = {literal}", quote_identifier(dialect, column)));
    }
    Ok(predicates.join(" AND "))
}

fn invalid_edit(message: impl Into<String>) -> CoreError {
    CoreError::Query(format!("invalid edit: {}", message.into()))
}

fn validate_cell_strings(value: &CellValue, context: &str) -> CoreResult<()> {
    if let CellValue::Text(text) | CellValue::Other(text) = value
        && text.contains('\0')
    {
        return Err(invalid_edit(format!("{context} contains a NUL character")));
    }
    Ok(())
}

/// Whether MySQL would read `text` as the position of an `ENUM` or `SET` member.
///
/// It does so for numbers that are not members themselves, even in strict mode.
fn is_mysql_member_index(sql_type: &str, text: &str) -> bool {
    let lower = sql_type.to_ascii_lowercase();
    if !lower.starts_with("enum(") && !lower.starts_with("set(") {
        return false;
    }
    let number = text.trim();
    let digits = number.strip_prefix(['+', '-']).unwrap_or(number);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    // Quotes inside a member are doubled, so this only finds whole members.
    let member = format!("'{}'", text.trim_end());
    !sql_type.match_indices(&member).any(|(start, _)| {
        sql_type[..start].ends_with(['(', ','])
            && sql_type[start + member.len()..].starts_with([')', ','])
    })
}

fn validate_row_shape(target: &EditTarget, row: &RowEdit) -> CoreResult<()> {
    if target.key.is_empty() {
        return Err(invalid_edit("edit target has no primary key"));
    }
    if row.key.len() != target.key.len() {
        return Err(invalid_edit(format!(
            "row key has {} values, expected {}",
            row.key.len(),
            target.key.len()
        )));
    }

    for (position, value) in row.key.iter().enumerate() {
        if matches!(value, CellValue::Null) {
            return Err(invalid_edit(format!(
                "primary key value at position {position} is NULL"
            )));
        }
        validate_cell_strings(value, "primary key value")?;
    }
    for &column_index in &target.key {
        match target.columns.get(column_index) {
            Some(Some(_)) => {}
            _ => {
                return Err(invalid_edit(format!(
                    "primary key column index {column_index} is not a base column"
                )));
            }
        }
    }

    if row.cells.is_empty() {
        return Err(invalid_edit("row has no cell edits"));
    }

    let mut seen_columns = std::collections::HashSet::new();
    for cell in &row.cells {
        let Some(Some(column)) = target.columns.get(cell.col) else {
            return Err(invalid_edit(format!(
                "column index {} is out of bounds or not a base column",
                cell.col
            )));
        };
        column.editable.as_ref().map_err(|reason| {
            invalid_edit(format!("column {} is not editable: {reason}", column.name))
        })?;
        if target.key.contains(&cell.col) {
            return Err(invalid_edit(format!(
                "primary key column {} cannot be edited",
                column.name
            )));
        }
        if !seen_columns.insert(cell.col) {
            return Err(invalid_edit(format!(
                "column {} is edited more than once in the same row",
                column.name
            )));
        }

        validate_cell_strings(&cell.old, "old cell value")?;
        match &cell.new {
            EditValue::Null => {
                if !column.nullable {
                    return Err(invalid_edit(format!(
                        "column {} is not nullable",
                        column.name
                    )));
                }
            }
            EditValue::Text(text) => {
                if text.contains('\0') {
                    return Err(invalid_edit(format!(
                        "new value for column {} contains a NUL character",
                        column.name
                    )));
                }
                if text.is_empty() && column.class != ValueClass::Text {
                    return Err(invalid_edit(format!(
                        "empty string is not valid for column {} of type {}",
                        column.name, column.sql_type
                    )));
                }
                // MySQL rounds fractions silently and stores the text `1` in a `BIT` as 0x31.
                if target.dialect == Dialect::MySql
                    && column.class == ValueClass::Integer
                    && mysql_bare_literal(column.class, text).is_none()
                {
                    return Err(invalid_edit(format!(
                        "column {} of type {} only accepts whole numbers",
                        column.name, column.sql_type
                    )));
                }
                if target.dialect == Dialect::MySql && is_mysql_member_index(&column.sql_type, text)
                {
                    return Err(invalid_edit(format!(
                        "column {} of type {} has no value '{text}'",
                        column.name, column.sql_type
                    )));
                }
            }
        }
    }

    Ok(())
}

/// Validates a batch before any SQL is sent to the server.
pub fn validate_batch(batch: &EditBatch) -> CoreResult<()> {
    if batch.read_only {
        return Err(CoreError::ReadOnlyViolation(
            "edit batch is read-only".to_string(),
        ));
    }
    if batch.rows.is_empty() {
        return Err(invalid_edit("edit batch has no rows"));
    }

    let mut keys: Vec<Vec<CellValue>> = Vec::with_capacity(batch.rows.len());
    for (row_index, row) in batch.rows.iter().enumerate() {
        validate_row_shape(&batch.target, row)?;
        if keys.iter().any(|existing| existing == &row.key) {
            return Err(invalid_edit(format!(
                "row {row_index} duplicates the key of an earlier row"
            )));
        }
        keys.push(row.key.clone());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ValueSlot {
    Null,
    Text(Arc<str>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Assignment {
    column: String,
    class: ValueClass,
    sql_type: String,
    value: ValueSlot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Predicate {
    IsNull {
        column: String,
    },
    Equals {
        column: String,
        class: ValueClass,
        sql_type: String,
        value: Arc<str>,
        /// Compare MySQL text byte by byte: its collations usually ignore case and accents.
        exact: bool,
    },
}

/// A built `UPDATE` that can be rendered as preview SQL or as a parameterized statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateStatement {
    dialect: Dialect,
    table_parts: Vec<String>,
    assignments: Vec<Assignment>,
    predicates: Vec<Predicate>,
}

fn old_cell_text(cell: &CellValue) -> CoreResult<Arc<str>> {
    match cell {
        CellValue::Null => Err(invalid_edit(
            "NULL is not allowed in a key or equality predicate",
        )),
        CellValue::Bool(value) => Ok(Arc::from(if *value { "true" } else { "false" })),
        CellValue::Int(value) => Ok(Arc::from(value.to_string())),
        CellValue::Float(value) => {
            let text = if value.is_nan() {
                "NaN".to_string()
            } else if *value == f64::INFINITY {
                "Infinity".to_string()
            } else if *value == f64::NEG_INFINITY {
                "-Infinity".to_string()
            } else {
                value.to_string()
            };
            Ok(Arc::from(text))
        }
        CellValue::Text(value) | CellValue::Other(value) => Ok(Arc::clone(value)),
        CellValue::Bytes(_) => Err(invalid_edit(
            "binary values cannot be used in edit predicates",
        )),
    }
}

/// Builds the parameterized `UPDATE` for one row edit.
pub fn build_update(target: &EditTarget, row: &RowEdit) -> CoreResult<UpdateStatement> {
    if target.dialect == Dialect::ClickHouse {
        return Err(CoreError::Unsupported(
            "inline editing is not supported for ClickHouse",
        ));
    }
    validate_row_shape(target, row)?;

    let mut assignments = Vec::with_capacity(row.cells.len());
    for cell in &row.cells {
        let column = target
            .columns
            .get(cell.col)
            .and_then(Option::as_ref)
            .ok_or_else(|| invalid_edit("validated edit column is missing"))?;
        let value = match &cell.new {
            EditValue::Null => ValueSlot::Null,
            EditValue::Text(text) => ValueSlot::Text(Arc::clone(text)),
        };
        assignments.push(Assignment {
            column: column.name.clone(),
            class: column.class,
            sql_type: column.sql_type.clone(),
            value,
        });
    }

    let mut predicates = Vec::new();
    for (position, &column_index) in target.key.iter().enumerate() {
        let column = target
            .columns
            .get(column_index)
            .and_then(Option::as_ref)
            .ok_or_else(|| invalid_edit("validated primary key column is missing"))?;
        let value = old_cell_text(&row.key[position])?;
        predicates.push(Predicate::Equals {
            column: column.name.clone(),
            class: column.class,
            sql_type: column.sql_type.clone(),
            value,
            // The key is unique under its own collation, and this comparison uses the index.
            exact: false,
        });
    }

    for cell in &row.cells {
        let column = target
            .columns
            .get(cell.col)
            .and_then(Option::as_ref)
            .ok_or_else(|| invalid_edit("validated edit column is missing"))?;
        if !column.comparable {
            continue;
        }
        match &cell.old {
            CellValue::Null => predicates.push(Predicate::IsNull {
                column: column.name.clone(),
            }),
            other => predicates.push(Predicate::Equals {
                column: column.name.clone(),
                class: column.class,
                sql_type: column.sql_type.clone(),
                value: old_cell_text(other)?,
                exact: target.dialect == Dialect::MySql && column.class == ValueClass::Text,
            }),
        }
    }

    let table_parts = match target.dialect {
        Dialect::Postgres => vec![target.schema.clone(), target.table.clone()],
        Dialect::TSql => match &target.database {
            Some(database) if !database.is_empty() => {
                vec![
                    database.clone(),
                    target.schema.clone(),
                    target.table.clone(),
                ]
            }
            _ => vec![target.schema.clone(), target.table.clone()],
        },
        // A MySQL schema is the database itself; without one the current database applies.
        Dialect::MySql if target.schema.is_empty() => vec![target.table.clone()],
        Dialect::MySql => vec![target.schema.clone(), target.table.clone()],
        Dialect::ClickHouse if target.schema.is_empty() => vec![target.table.clone()],
        Dialect::ClickHouse => vec![target.schema.clone(), target.table.clone()],
    };

    Ok(UpdateStatement {
        dialect: target.dialect,
        table_parts,
        assignments,
        predicates,
    })
}

enum Renderer<'a> {
    Preview,
    Parameterized { params: &'a mut Vec<CellValue> },
}

impl Renderer<'_> {
    fn value_token(&mut self, dialect: Dialect, value: &CellValue) -> String {
        match self {
            Self::Preview => match value {
                CellValue::Null => "NULL".to_string(),
                CellValue::Text(text) | CellValue::Other(text) => match dialect {
                    Dialect::Postgres | Dialect::ClickHouse => pg_literal(text),
                    Dialect::TSql => tsql_literal(text),
                    Dialect::MySql => mysql_literal(text),
                },
                other => {
                    let text = other.to_string();
                    match dialect {
                        Dialect::Postgres | Dialect::ClickHouse => pg_literal(&text),
                        Dialect::TSql => tsql_literal(&text),
                        Dialect::MySql => mysql_literal(&text),
                    }
                }
            },
            Self::Parameterized { params } => {
                let index = params.len() + 1;
                params.push(value.clone());
                match dialect {
                    Dialect::Postgres => format!("${index}"),
                    Dialect::TSql => format!("@P{index}"),
                    Dialect::MySql | Dialect::ClickHouse => "?".to_string(),
                }
            }
        }
    }

    fn rendered_value(
        &mut self,
        dialect: Dialect,
        class: ValueClass,
        sql_type: &str,
        slot: &ValueSlot,
    ) -> String {
        match slot {
            ValueSlot::Null => self.value_token(dialect, &CellValue::Null),
            ValueSlot::Text(text) => {
                if dialect == Dialect::MySql
                    && let Some(literal) = mysql_bare_literal(class, text)
                {
                    return literal.to_string();
                }
                let token = self.value_token(dialect, &CellValue::Text(Arc::clone(text)));
                wrap_mssql_convert(dialect, class, sql_type, token)
            }
        }
    }
}

pub(crate) fn pg_literal(value: &str) -> String {
    let has_backslash = value.contains('\\');
    let mut escaped = String::with_capacity(value.len() + 2);
    for character in value.chars() {
        match character {
            '\'' => escaped.push_str("''"),
            '\\' if has_backslash => escaped.push_str("\\\\"),
            other => escaped.push(other),
        }
    }
    if has_backslash {
        format!("E'{escaped}'")
    } else {
        format!("'{escaped}'")
    }
}

/// Renders a MySQL string literal, assuming the default backslash-escaping SQL mode.
fn mysql_literal(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
}

/// Returns `text` as a MySQL literal that needs no quotes, when its type calls for one.
///
/// MySQL compares numbers with strings as floating point, which mixes up neighbouring large
/// values, so exact numbers are written as numeric literals. Only digits, a sign and a decimal
/// point ever pass. Zero dates become `0`, because strict servers reject their text form even in
/// a comparison.
pub fn mysql_bare_literal(class: ValueClass, text: &str) -> Option<&str> {
    let is_digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    match class {
        ValueClass::Integer => is_digits(unsigned).then_some(text),
        ValueClass::Decimal => {
            let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
            (is_digits(whole) && is_digits(fraction)).then_some(text)
        }
        ValueClass::Temporal => (text.starts_with("0000-00-00")
            && text
                .bytes()
                .all(|byte| matches!(byte, b'0' | b'-' | b':' | b'.' | b' ')))
        .then_some("0"),
        _ => None,
    }
}

/// Returns `text` when it is the value of an integer or decimal column.
fn exact_mysql_number<'a>(sql_type: &str, text: &'a str) -> Option<&'a str> {
    let name = sql_type.split(['(', ' ']).next()?.to_ascii_lowercase();
    let is_exact = matches!(
        name.as_str(),
        "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "decimal"
    );
    is_exact
        .then(|| mysql_bare_literal(ValueClass::Decimal, text))
        .flatten()
}

fn tsql_literal(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push_str("N'");
    for character in value.chars() {
        if character == '\'' {
            escaped.push_str("''");
        } else {
            escaped.push(character);
        }
    }
    escaped.push('\'');
    escaped
}

/// Returns the normalized base name when `sql_type` names a built-in SQL Server type.
///
/// User-defined alias types (for example `dbo.MyCode` or bare `MyCode`) return `None`; a plain
/// string literal is let through to SQL Server's implicit conversion instead of emitting a
/// `CONVERT` that the server rejects for alias types.
fn mssql_builtin_type(sql_type: &str) -> Option<String> {
    let base = sql_type
        .trim()
        .split(['(', ' '])
        .next()
        .unwrap_or("")
        .trim_matches(['[', ']'])
        .trim()
        .to_ascii_lowercase();
    if base.is_empty() || base.contains('.') {
        return None;
    }
    matches!(
        base.as_str(),
        "date"
            | "datetime"
            | "datetime2"
            | "smalldatetime"
            | "datetimeoffset"
            | "time"
            | "uniqueidentifier"
            | "decimal"
            | "numeric"
            | "money"
            | "smallmoney"
            | "float"
            | "real"
            | "int"
            | "bigint"
            | "smallint"
            | "tinyint"
            | "bit"
            | "char"
            | "nchar"
            | "varchar"
            | "nvarchar"
            | "text"
            | "ntext"
            | "xml"
            | "sql_variant"
    )
    .then_some(base)
}

/// Returns the T-SQL `CONVERT` style that makes a string-to-temporal conversion independent of
/// the session `DATEFORMAT` / login language, or `None` when the type needs no style.
///
/// This is shared by the SQL renderer and the MSSQL provider so both always emit identical
/// conversions for `datetime`, `smalldatetime`, `datetime2` and `date`.
pub fn mssql_convert_style(sql_type: &str) -> Option<&'static str> {
    let base = sql_type
        .trim()
        .split(['(', ' '])
        .next()
        .unwrap_or("")
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    match base.as_str() {
        "date" => Some("23"),
        "datetime" | "smalldatetime" | "datetime2" => Some("121"),
        _ => None,
    }
}

/// Wraps a T-SQL value expression in `CONVERT(sql_type, ...)`, adding the language-independent
/// style when [`mssql_convert_style`] knows one.
pub fn mssql_convert_expression(sql_type: &str, token: &str) -> String {
    match mssql_convert_style(sql_type) {
        Some(style) => format!("CONVERT({sql_type}, {token}, {style})"),
        None => format!("CONVERT({sql_type}, {token})"),
    }
}

fn wrap_mssql_convert(
    dialect: Dialect,
    class: ValueClass,
    sql_type: &str,
    token: String,
) -> String {
    if dialect != Dialect::TSql || class == ValueClass::Text {
        return token;
    }
    mssql_convert_expression(sql_type, &token)
}

fn quote_identifier(dialect: Dialect, identifier: &str) -> String {
    match dialect {
        Dialect::Postgres => quote_ident(identifier),
        Dialect::TSql => quote_tsql_ident(identifier),
        Dialect::MySql => quote_mysql_ident(identifier),
        Dialect::ClickHouse => quote_clickhouse_ident(identifier),
    }
}

impl UpdateStatement {
    fn render(&self, renderer: &mut Renderer<'_>) -> String {
        let table = self
            .table_parts
            .iter()
            .map(|part| quote_identifier(self.dialect, part))
            .collect::<Vec<_>>()
            .join(".");

        let mut sql = format!("UPDATE {table} SET ");
        for (index, assignment) in self.assignments.iter().enumerate() {
            if index > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&quote_identifier(self.dialect, &assignment.column));
            sql.push_str(" = ");
            sql.push_str(&renderer.rendered_value(
                self.dialect,
                assignment.class,
                &assignment.sql_type,
                &assignment.value,
            ));
        }

        sql.push_str(" WHERE ");
        for (index, predicate) in self.predicates.iter().enumerate() {
            if index > 0 {
                sql.push_str(" AND ");
            }
            match predicate {
                Predicate::IsNull { column } => {
                    sql.push_str(&quote_identifier(self.dialect, column));
                    sql.push_str(" IS NULL");
                }
                Predicate::Equals {
                    column,
                    class,
                    sql_type,
                    value,
                    exact,
                } => {
                    let column = quote_identifier(self.dialect, column);
                    let slot = ValueSlot::Text(Arc::clone(value));
                    let value = renderer.rendered_value(self.dialect, *class, sql_type, &slot);
                    if *exact {
                        sql.push_str(&format!(
                            "CAST(CONVERT({column} USING utf8mb4) AS BINARY) = CAST({value} AS BINARY)"
                        ));
                    } else {
                        sql.push_str(&format!("{column} = {value}"));
                    }
                }
            }
        }

        sql
    }

    /// Returns SQL with inline literals for display / preview.
    pub fn preview_sql(&self) -> String {
        let mut renderer = Renderer::Preview;
        self.render(&mut renderer)
    }

    /// Returns SQL with dialect placeholders and the matching bound values.
    pub fn parameterized(&self) -> (String, Vec<CellValue>) {
        let mut params = Vec::new();
        let sql = {
            let mut renderer = Renderer::Parameterized {
                params: &mut params,
            };
            self.render(&mut renderer)
        };
        (sql, params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg_target() -> Arc<EditTarget> {
        Arc::new(EditTarget {
            dialect: Dialect::Postgres,
            database: None,
            schema: "public".to_string(),
            table: "users".to_string(),
            columns: vec![
                Some(EditColumn {
                    name: "id".to_string(),
                    sql_type: "integer".to_string(),
                    class: ValueClass::Integer,
                    nullable: false,
                    editable: Err("primary key columns cannot be edited".to_string()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "name".to_string(),
                    sql_type: "text".to_string(),
                    class: ValueClass::Text,
                    nullable: false,
                    editable: Ok(()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "score".to_string(),
                    sql_type: "integer".to_string(),
                    class: ValueClass::Integer,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "payload".to_string(),
                    sql_type: "jsonb".to_string(),
                    class: ValueClass::Json,
                    nullable: true,
                    editable: Ok(()),
                    comparable: false,
                }),
            ],
            key: vec![0],
        })
    }

    fn mssql_target() -> Arc<EditTarget> {
        Arc::new(EditTarget {
            dialect: Dialect::TSql,
            database: Some("app".to_string()),
            schema: "dbo".to_string(),
            table: "we]ird".to_string(),
            columns: vec![
                Some(EditColumn {
                    name: "id".to_string(),
                    sql_type: "int".to_string(),
                    class: ValueClass::Integer,
                    nullable: false,
                    editable: Err("primary key columns cannot be edited".to_string()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "name".to_string(),
                    sql_type: "nvarchar(50)".to_string(),
                    class: ValueClass::Text,
                    nullable: false,
                    editable: Ok(()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "amount".to_string(),
                    sql_type: "decimal(18,2)".to_string(),
                    class: ValueClass::Decimal,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "day".to_string(),
                    sql_type: "date".to_string(),
                    class: ValueClass::Temporal,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "moment".to_string(),
                    sql_type: "datetime2(7)".to_string(),
                    class: ValueClass::Temporal,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
            ],
            key: vec![0],
        })
    }

    fn cell(col: usize, old: CellValue, new: &str) -> CellEdit {
        CellEdit {
            col,
            old,
            new: EditValue::Text(Arc::from(new)),
        }
    }

    #[test]
    fn gate_accepts_single_table_selects() {
        assert_eq!(
            single_table_select("SELECT id, name FROM public.users", Dialect::Postgres).unwrap(),
            ParsedTable {
                database: None,
                schema: Some("public".to_string()),
                table: "users".to_string(),
            }
        );
        assert_eq!(
            single_table_select("SELECT TOP (10) * FROM dbo.users", Dialect::TSql).unwrap(),
            ParsedTable {
                database: None,
                schema: Some("dbo".to_string()),
                table: "users".to_string(),
            }
        );
        assert_eq!(
            single_table_select(
                "SELECT TOP 5 a FROM [mydb].[dbo].[users] AS u",
                Dialect::TSql
            )
            .unwrap(),
            ParsedTable {
                database: Some("mydb".to_string()),
                schema: Some("dbo".to_string()),
                table: "users".to_string(),
            }
        );
        assert_eq!(
            single_table_select(
                "SELECT u.name FROM users u WHERE u.id = 1",
                Dialect::Postgres
            )
            .unwrap()
            .table,
            "users"
        );
        assert_eq!(
            single_table_select(
                "SELECT t.id, (t.id + 1) AS next_id FROM users t WHERE t.id IN (SELECT id FROM other)",
                Dialect::Postgres
            )
            .unwrap()
            .table,
            "users"
        );
        assert_eq!(
            single_table_select(
                "SELECT \"from\" FROM \"from\" WHERE \"where\" = 'a;b' ORDER BY 1 LIMIT 10 OFFSET 2",
                Dialect::Postgres
            )
            .unwrap(),
            ParsedTable {
                database: None,
                schema: None,
                table: "from".to_string(),
            }
        );
        single_table_select(
            "/* lead */ SELECT * FROM users -- trail\n WHERE id = 1;",
            Dialect::Postgres,
        )
        .unwrap();
        single_table_select(
            "SELECT [from] FROM [dbo].[users] WHERE [a--b] = 1",
            Dialect::TSql,
        )
        .unwrap();
        single_table_select(
            "SELECT * FROM users ORDER BY id OFFSET 5 ROWS FETCH NEXT 10 ROWS ONLY",
            Dialect::TSql,
        )
        .unwrap();
    }

    #[test]
    fn gate_rejects_unsupported_shapes() {
        for (sql, dialect) in [
            ("SELECT DISTINCT name FROM users", Dialect::Postgres),
            ("SELECT * INTO copy FROM users", Dialect::Postgres),
            (
                "WITH x AS (SELECT * FROM users) SELECT * FROM x",
                Dialect::Postgres,
            ),
            (
                "SELECT * FROM users a JOIN users b ON a.id = b.id",
                Dialect::Postgres,
            ),
            ("SELECT * FROM users, roles", Dialect::Postgres),
            (
                "SELECT * FROM users CROSS APPLY fn(users.id)",
                Dialect::TSql,
            ),
            ("SELECT * FROM users GROUP BY id", Dialect::Postgres),
            ("SELECT * FROM users HAVING count(*) > 1", Dialect::Postgres),
            (
                "SELECT * FROM users UNION SELECT * FROM admins",
                Dialect::Postgres,
            ),
            (
                "SELECT * FROM users INTERSECT SELECT * FROM admins",
                Dialect::Postgres,
            ),
            (
                "SELECT * FROM users EXCEPT SELECT * FROM admins",
                Dialect::Postgres,
            ),
            ("SELECT * FROM users FOR UPDATE", Dialect::Postgres),
            ("SELECT * FROM users WITH (NOLOCK)", Dialect::TSql),
            ("SELECT * FROM users (NOLOCK)", Dialect::TSql),
            ("SELECT * FROM (SELECT * FROM users) x", Dialect::Postgres),
            (
                "SELECT * FROM users PIVOT (count(id) FOR x IN (y)) p",
                Dialect::TSql,
            ),
            (
                "SELECT * FROM users UNPIVOT (v FOR x IN (y)) p",
                Dialect::TSql,
            ),
            (
                "SELECT * FROM users WINDOW w AS (ORDER BY id)",
                Dialect::Postgres,
            ),
            ("SELECT (SELECT 1) AS x FROM users", Dialect::Postgres),
            (
                "SELECT * FROM users; SELECT * FROM admins",
                Dialect::Postgres,
            ),
            ("SELECT * FROM users;\nGO", Dialect::TSql),
            ("SELECT * FROM users GO", Dialect::TSql),
            (
                "SELECT * FROM users WHERE x = 'unterminated",
                Dialect::Postgres,
            ),
            ("SELECT * FROM users WHERE x = 'a\\b'", Dialect::Postgres),
            ("SELECT * FROM users /* unterminated", Dialect::Postgres),
            ("SELECT \"unterminated FROM users", Dialect::Postgres),
            (
                "SELECT * FROM users WHERE x = 1 ORDER id",
                Dialect::Postgres,
            ),
            ("SELECT TOP 10 * FROM users", Dialect::Postgres),
        ] {
            assert!(
                single_table_select(sql, dialect).is_err(),
                "expected rejection for {sql:?} ({dialect:?})"
            );
        }
    }

    #[test]
    fn gate_accepts_quoted_keywords_and_literals() {
        let parsed = single_table_select(
            "SELECT \"select\" FROM \"my \"\"table\"\"\" WHERE id = ';'",
            Dialect::Postgres,
        )
        .unwrap();
        assert_eq!(parsed.table, "my \"table\"");
        let parsed =
            single_table_select("SELECT [select] FROM [my]]table]", Dialect::TSql).unwrap();
        assert_eq!(parsed.table, "my]table");
    }

    #[test]
    fn validate_rejects_invalid_batches() {
        let target = pg_target();
        let base_row = RowEdit {
            key: vec![CellValue::Int(1)],
            cells: vec![cell(1, CellValue::text("old"), "new")],
        };

        let empty = EditBatch {
            target: target.clone(),
            rows: Vec::new(),
            read_only: false,
        };
        assert!(validate_batch(&empty).is_err());

        let read_only = EditBatch {
            target: target.clone(),
            rows: vec![base_row.clone()],
            read_only: true,
        };
        assert!(matches!(
            validate_batch(&read_only),
            Err(CoreError::ReadOnlyViolation(_))
        ));

        let null_key = EditBatch {
            target: target.clone(),
            rows: vec![RowEdit {
                key: vec![CellValue::Null],
                cells: vec![cell(1, CellValue::text("old"), "new")],
            }],
            read_only: false,
        };
        assert!(validate_batch(&null_key).is_err());

        let duplicate_key = EditBatch {
            target: target.clone(),
            rows: vec![base_row.clone(), base_row.clone()],
            read_only: false,
        };
        assert!(validate_batch(&duplicate_key).is_err());

        let non_editable = EditBatch {
            target: target.clone(),
            rows: vec![RowEdit {
                key: vec![CellValue::Int(1)],
                cells: vec![cell(0, CellValue::Int(1), "2")],
            }],
            read_only: false,
        };
        assert!(validate_batch(&non_editable).is_err());

        let null_into_not_null = EditBatch {
            target: target.clone(),
            rows: vec![RowEdit {
                key: vec![CellValue::Int(1)],
                cells: vec![CellEdit {
                    col: 1,
                    old: CellValue::text("old"),
                    new: EditValue::Null,
                }],
            }],
            read_only: false,
        };
        assert!(validate_batch(&null_into_not_null).is_err());

        let empty_integer = EditBatch {
            target: target.clone(),
            rows: vec![RowEdit {
                key: vec![CellValue::Int(1)],
                cells: vec![cell(2, CellValue::Int(5), "")],
            }],
            read_only: false,
        };
        assert!(validate_batch(&empty_integer).is_err());

        let empty_text = EditBatch {
            target: target.clone(),
            rows: vec![RowEdit {
                key: vec![CellValue::Int(1)],
                cells: vec![cell(1, CellValue::text("old"), "")],
            }],
            read_only: false,
        };
        assert!(validate_batch(&empty_text).is_ok());

        let nul = EditBatch {
            target: target.clone(),
            rows: vec![RowEdit {
                key: vec![CellValue::Int(1)],
                cells: vec![cell(1, CellValue::text("old"), "a\0b")],
            }],
            read_only: false,
        };
        assert!(validate_batch(&nul).is_err());

        let duplicate_col = EditBatch {
            target: target.clone(),
            rows: vec![RowEdit {
                key: vec![CellValue::Int(1)],
                cells: vec![
                    cell(1, CellValue::text("old"), "a"),
                    cell(1, CellValue::text("old"), "b"),
                ],
            }],
            read_only: false,
        };
        assert!(validate_batch(&duplicate_col).is_err());

        let out_of_bounds = EditBatch {
            target,
            rows: vec![RowEdit {
                key: vec![CellValue::Int(1)],
                cells: vec![cell(99, CellValue::text("old"), "new")],
            }],
            read_only: false,
        };
        assert!(validate_batch(&out_of_bounds).is_err());
    }

    #[test]
    fn build_update_postgres_quotes_and_binds() {
        let target = pg_target();
        let row = RowEdit {
            key: vec![CellValue::Int(7)],
            cells: vec![
                cell(1, CellValue::text("O'Neil\\"), "Ayşe ğüşiöçĞÜŞİÖÇ"),
                cell(2, CellValue::Null, "42"),
                cell(3, CellValue::text("{\"a\":1}"), "{\"b\":2}"),
            ],
        };
        let statement = build_update(&target, &row).unwrap();

        assert_eq!(
            statement.preview_sql(),
            "UPDATE \"public\".\"users\" SET \"name\" = 'Ayşe ğüşiöçĞÜŞİÖÇ', \"score\" = '42', \
             \"payload\" = '{\"b\":2}' WHERE \"id\" = '7' AND \"name\" = E'O''Neil\\\\' AND \
             \"score\" IS NULL"
        );

        let (sql, params) = statement.parameterized();
        assert_eq!(
            sql,
            "UPDATE \"public\".\"users\" SET \"name\" = $1, \"score\" = $2, \"payload\" = $3 \
             WHERE \"id\" = $4 AND \"name\" = $5 AND \"score\" IS NULL"
        );
        assert_eq!(
            params,
            vec![
                CellValue::text("Ayşe ğüşiöçĞÜŞİÖÇ"),
                CellValue::text("42"),
                CellValue::text("{\"b\":2}"),
                CellValue::text("7"),
                CellValue::text("O'Neil\\"),
            ]
        );
    }

    #[test]
    fn build_update_mssql_qualifies_and_converts() {
        let target = mssql_target();
        let row = RowEdit {
            key: vec![CellValue::Int(3)],
            cells: vec![
                cell(1, CellValue::text("old's"), "Yeni'Değer"),
                cell(3, CellValue::Null, "2026-12-17"),
                cell(
                    4,
                    CellValue::text("2020-01-01 00:00:00"),
                    "2026-12-17 12:34:56",
                ),
            ],
        };
        let statement = build_update(&target, &row).unwrap();

        assert_eq!(
            statement.preview_sql(),
            "UPDATE [app].[dbo].[we]]ird] SET [name] = N'Yeni''Değer', [day] = CONVERT(date, \
             N'2026-12-17', 23), [moment] = CONVERT(datetime2(7), N'2026-12-17 12:34:56', 121) \
             WHERE [id] = CONVERT(int, N'3') AND [name] = N'old''s' AND [day] IS NULL AND \
             [moment] = CONVERT(datetime2(7), N'2020-01-01 00:00:00', 121)"
        );

        let (sql, params) = statement.parameterized();
        assert_eq!(
            sql,
            "UPDATE [app].[dbo].[we]]ird] SET [name] = @P1, [day] = CONVERT(date, @P2, 23), \
             [moment] = CONVERT(datetime2(7), @P3, 121) WHERE [id] = CONVERT(int, @P4) AND \
             [name] = @P5 AND [day] IS NULL AND [moment] = CONVERT(datetime2(7), @P6, 121)"
        );
        assert_eq!(
            params,
            vec![
                CellValue::text("Yeni'Değer"),
                CellValue::text("2026-12-17"),
                CellValue::text("2026-12-17 12:34:56"),
                CellValue::text("3"),
                CellValue::text("old's"),
                CellValue::text("2020-01-01 00:00:00"),
            ]
        );
    }

    #[test]
    fn build_update_sets_null_and_skips_non_comparable_old_values() {
        let target = pg_target();
        let row = RowEdit {
            key: vec![CellValue::Int(1)],
            cells: vec![
                CellEdit {
                    col: 2,
                    old: CellValue::Int(9),
                    new: EditValue::Null,
                },
                cell(3, CellValue::text("{\"a\":1}"), "{\"b\":2}"),
            ],
        };
        let statement = build_update(&target, &row).unwrap();
        assert_eq!(
            statement.preview_sql(),
            "UPDATE \"public\".\"users\" SET \"score\" = NULL, \"payload\" = '{\"b\":2}' \
             WHERE \"id\" = '1' AND \"score\" = '9'"
        );
        let (sql, params) = statement.parameterized();
        assert_eq!(
            sql,
            "UPDATE \"public\".\"users\" SET \"score\" = $1, \"payload\" = $2 \
             WHERE \"id\" = $3 AND \"score\" = $4"
        );
        assert_eq!(
            params,
            vec![
                CellValue::Null,
                CellValue::text("{\"b\":2}"),
                CellValue::text("1"),
                CellValue::text("9"),
            ]
        );
    }

    #[test]
    fn build_update_supports_composite_keys() {
        let target = EditTarget {
            dialect: Dialect::Postgres,
            database: None,
            schema: "s".to_string(),
            table: "t".to_string(),
            columns: vec![
                Some(EditColumn {
                    name: "a".to_string(),
                    sql_type: "uuid".to_string(),
                    class: ValueClass::Uuid,
                    nullable: false,
                    editable: Err("pk".to_string()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "b".to_string(),
                    sql_type: "text".to_string(),
                    class: ValueClass::Text,
                    nullable: false,
                    editable: Err("pk".to_string()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "v".to_string(),
                    sql_type: "integer".to_string(),
                    class: ValueClass::Integer,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
            ],
            key: vec![0, 1],
        };
        let row = RowEdit {
            key: vec![
                CellValue::text("deadbeef-0123-4567-89ab-cdef00112233"),
                CellValue::text("tr"),
            ],
            cells: vec![cell(2, CellValue::Null, "5")],
        };
        let statement = build_update(&target, &row).unwrap();
        assert_eq!(
            statement.preview_sql(),
            "UPDATE \"s\".\"t\" SET \"v\" = '5' WHERE \"a\" = \
             'deadbeef-0123-4567-89ab-cdef00112233' AND \"b\" = 'tr' AND \"v\" IS NULL"
        );
    }

    #[test]
    fn mssql_datetime_columns_use_language_independent_convert_styles() {
        let target = Arc::new(EditTarget {
            dialect: Dialect::TSql,
            database: Some("app".to_string()),
            schema: "dbo".to_string(),
            table: "events".to_string(),
            columns: vec![
                Some(EditColumn {
                    name: "id".to_string(),
                    sql_type: "int".to_string(),
                    class: ValueClass::Integer,
                    nullable: false,
                    editable: Err("primary key columns cannot be edited".to_string()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "day".to_string(),
                    sql_type: "date".to_string(),
                    class: ValueClass::Temporal,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "created_at".to_string(),
                    sql_type: "datetime".to_string(),
                    class: ValueClass::Temporal,
                    nullable: true,
                    editable: Ok(()),
                    comparable: false,
                }),
                Some(EditColumn {
                    name: "start_at".to_string(),
                    sql_type: "smalldatetime".to_string(),
                    class: ValueClass::Temporal,
                    nullable: true,
                    editable: Ok(()),
                    comparable: false,
                }),
                Some(EditColumn {
                    name: "precise_at".to_string(),
                    sql_type: "datetime2(7)".to_string(),
                    class: ValueClass::Temporal,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
            ],
            key: vec![0],
        });
        let row = RowEdit {
            key: vec![CellValue::Int(1)],
            cells: vec![
                cell(1, CellValue::Null, "2026-12-17"),
                cell(2, CellValue::Null, "2026-12-17 12:34:56"),
                cell(3, CellValue::Null, "2026-12-17 12:34:00"),
                cell(4, CellValue::Null, "2026-12-17 12:34:56.1234567"),
            ],
        };
        let statement = build_update(&target, &row).unwrap();
        let preview = statement.preview_sql();

        assert!(
            preview.contains("CONVERT(date, N'2026-12-17', 23)"),
            "{preview}"
        );
        assert!(
            preview.contains("CONVERT(datetime, N'2026-12-17 12:34:56', 121)"),
            "{preview}"
        );
        assert!(
            preview.contains("CONVERT(smalldatetime, N'2026-12-17 12:34:00', 121)"),
            "{preview}"
        );
        assert!(
            preview.contains("CONVERT(datetime2(7), N'2026-12-17 12:34:56.1234567', 121)"),
            "{preview}"
        );

        let (sql, _) = statement.parameterized();
        assert!(sql.contains("CONVERT(datetime, @P2, 121)"), "{sql}");
        assert!(sql.contains("CONVERT(smalldatetime, @P3, 121)"), "{sql}");

        assert_eq!(mssql_convert_style("datetime"), Some("121"));
        assert_eq!(mssql_convert_style("smalldatetime"), Some("121"));
        assert_eq!(mssql_convert_style("datetime2(7)"), Some("121"));
        assert_eq!(mssql_convert_style("date"), Some("23"));
        assert_eq!(mssql_convert_style("int"), None);
    }

    #[test]
    fn preview_and_parameterized_share_structure() {
        let target = mssql_target();
        let row = RowEdit {
            key: vec![CellValue::Int(10)],
            cells: vec![
                cell(1, CellValue::text("a"), "b"),
                cell(2, CellValue::Null, "12.50"),
            ],
        };
        let statement = build_update(&target, &row).unwrap();
        let preview = statement.preview_sql();
        let (parameterized, params) = statement.parameterized();
        assert_eq!(params.len(), 4);
        assert!(preview.contains("UPDATE [app].[dbo].[we]]ird] SET [name] = N'b'"));
        assert!(parameterized.contains("UPDATE [app].[dbo].[we]]ird] SET [name] = @P1"));
        assert!(preview.contains("CONVERT(decimal(18,2), N'12.50')"));
        assert!(parameterized.contains("CONVERT(decimal(18,2), @P2)"));
        assert!(preview.contains("WHERE [id] = CONVERT(int, N'10') AND [name] = N'a'"));
        assert!(parameterized.contains("WHERE [id] = CONVERT(int, @P3) AND [name] = @P4"));
    }

    #[test]
    fn parse_single_table_query_folds_postgres_bare_names_and_detects_plain_projection() {
        let parsed =
            parse_single_table_query("SELECT * FROM Public.Users", Dialect::Postgres).unwrap();
        assert_eq!(parsed.table.schema.as_deref(), Some("public"));
        assert_eq!(parsed.table.table, "users");
        assert!(parsed.plain_projection);

        let quoted =
            parse_single_table_query("SELECT * FROM \"Public\".\"Users\"", Dialect::Postgres)
                .unwrap();
        assert_eq!(quoted.table.schema.as_deref(), Some("Public"));
        assert_eq!(quoted.table.table, "Users");

        let tsql = parse_single_table_query("SELECT * FROM dbo.Users", Dialect::TSql).unwrap();
        assert_eq!(tsql.table.schema.as_deref(), Some("dbo"));
        assert_eq!(tsql.table.table, "Users");

        for plain in [
            "SELECT * FROM t",
            "SELECT t.* FROM t",
            "SELECT id, name FROM t",
            "SELECT t.id, \"Name\" FROM t",
        ] {
            assert!(
                parse_single_table_query(plain, Dialect::Postgres)
                    .unwrap()
                    .plain_projection,
                "{plain:?} should be plain"
            );
        }
        for complex in [
            "SELECT id + 1 FROM t",
            "SELECT id AS x FROM t",
            "SELECT id x FROM t",
            "SELECT count(*) FROM t",
            "SELECT 'x' FROM t",
            "SELECT id, FROM t",
        ] {
            let parsed = parse_single_table_query(complex, Dialect::Postgres);
            if let Ok(parsed) = parsed {
                assert!(!parsed.plain_projection, "{complex:?} should not be plain");
            }
        }
    }

    #[test]
    fn postgres_bare_identifier_folding_is_ascii_only() {
        let non_ascii = parse_single_table_query("SELECT * FROM Ürün", Dialect::Postgres).unwrap();
        assert_eq!(non_ascii.table.table, "Ürün");
        let ascii = parse_single_table_query("SELECT * FROM Users", Dialect::Postgres).unwrap();
        assert_eq!(ascii.table.table, "users");
    }

    #[test]
    fn compose_filter_rejects_unsafe_expressions() {
        let base = "SELECT * FROM users";
        for expr in [
            "",
            "   \n\t ",
            "1=1; DROP TABLE t",
            "1=1) SELECT 2 --",
            "1=1) PRINT 'x' SELECT (1",
            "1=1\nGO\nSELECT 1",
            "$$'$$); SELECT 1; SELECT ('",
            "/*",
            "(a = 1",
            "a = 1)",
            "name = 'unterminated",
            "name = 'a\\b'",
        ] {
            assert!(
                compose_filter(base, expr, Dialect::Postgres).is_err(),
                "expected rejection for {expr:?}"
            );
        }
        assert!(compose_filter(base, "1=1\nGO\nSELECT 1", Dialect::TSql).is_err());
        assert!(compose_filter(base, "id = 1; SELECT 2", Dialect::TSql).is_err());
        assert!(compose_filter("DELETE FROM users", "id = 1", Dialect::Postgres).is_err());
        assert!(
            compose_filter("SELECT * FROM users; SELECT 1", "id = 1", Dialect::Postgres).is_err()
        );
    }

    #[test]
    fn compose_filter_splices_where_and_preserves_precedence() {
        assert_eq!(
            compose_filter(
                "SELECT * FROM users",
                "id = 1 OR name = 'a;b'",
                Dialect::Postgres
            )
            .unwrap(),
            "SELECT * FROM users WHERE (\nid = 1 OR name = 'a;b'\n)"
        );
        assert_eq!(
            compose_filter(
                "SELECT * FROM users WHERE x = 1 ORDER BY id",
                "a = 1 OR b = 2",
                Dialect::Postgres
            )
            .unwrap(),
            "SELECT * FROM users WHERE (\nx = 1\n) AND (\na = 1 OR b = 2\n) ORDER BY id"
        );
        assert_eq!(
            compose_filter(
                "SELECT u.id FROM public.Users AS u LIMIT 10",
                "id IN (SELECT id FROM other)",
                Dialect::Postgres
            )
            .unwrap(),
            "SELECT u.id FROM public.Users AS u WHERE (\nid IN (SELECT id FROM other)\n) LIMIT 10"
        );
        let commented = compose_filter(
            "SELECT * FROM users WHERE active = true",
            "x = 1 -- note",
            Dialect::Postgres,
        )
        .unwrap();
        assert!(commented.contains("(\nx = 1 -- note\n)"), "{commented}");
        single_table_select(&commented, Dialect::Postgres).unwrap();

        let tsql = compose_filter(
            "SELECT TOP (5) * FROM [dbo].[orders] WHERE [id] = 1",
            "[status] = N'open'",
            Dialect::TSql,
        )
        .unwrap();
        assert_eq!(
            tsql,
            "SELECT TOP (5) * FROM [dbo].[orders] WHERE (\n[id] = 1\n) AND (\n[status] = N'open'\n)"
        );
    }

    #[test]
    fn key_predicate_uses_plain_literal_for_mssql_alias_types() {
        let value = CellValue::text("ABC");
        assert_eq!(
            key_predicate(&[("code", "dbo.MyCode", &value)], Dialect::TSql).unwrap(),
            "[code] = N'ABC'"
        );
        assert_eq!(
            key_predicate(&[("code", "MyCode", &value)], Dialect::TSql).unwrap(),
            "[code] = N'ABC'"
        );
        assert_eq!(
            key_predicate(&[("id", "int", &CellValue::text("7"))], Dialect::TSql).unwrap(),
            "[id] = CONVERT(int, N'7')"
        );
        assert_eq!(
            key_predicate(&[("code", "[nvarchar](20)", &value)], Dialect::TSql).unwrap(),
            "[code] = CONVERT([nvarchar](20), N'ABC')"
        );
    }

    #[test]
    fn key_predicate_keeps_large_mysql_numbers_exact() {
        let predicate = |sql_type: &str, text: &str| {
            key_predicate(&[("id", sql_type, &CellValue::text(text))], Dialect::MySql).unwrap()
        };
        assert_eq!(
            predicate("decimal(20,0)", "9007199254740993"),
            "`id` = 9007199254740993"
        );
        assert_eq!(
            predicate("BIGINT UNSIGNED", "18446744073709551615"),
            "`id` = 18446744073709551615"
        );
        assert_eq!(predicate("decimal(5,2)", "-1.50"), "`id` = -1.50");
        assert_eq!(predicate("varchar(20)", "007"), "`id` = '007'");
        assert_eq!(predicate("int", "1 OR 1=1"), "`id` = '1 OR 1=1'");
    }

    #[test]
    fn key_predicate_quotes_values_and_rejects_unrepresentable_keys() {
        let text = CellValue::text("O'Brien");
        assert_eq!(
            key_predicate(
                &[
                    ("id", "integer", &CellValue::Int(7)),
                    ("tenant", "text", &text),
                ],
                Dialect::Postgres
            )
            .unwrap(),
            "\"id\" = 7 AND \"tenant\" = 'O''Brien'"
        );
        assert_eq!(
            key_predicate(
                &[("active", "boolean", &CellValue::Bool(true))],
                Dialect::Postgres
            )
            .unwrap(),
            "\"active\" = 'true'"
        );
        assert_eq!(
            key_predicate(&[("active", "bit", &CellValue::Bool(false))], Dialect::TSql).unwrap(),
            "[active] = 0"
        );
        assert_eq!(
            key_predicate(
                &[
                    ("id", "int", &CellValue::Int(7)),
                    ("day", "date", &CellValue::text("2024-01-02")),
                    (
                        "moment",
                        "datetime2(7)",
                        &CellValue::text("2024-01-02 03:04:05")
                    ),
                    ("ratio", "float", &CellValue::Float(1.5)),
                ],
                Dialect::TSql
            )
            .unwrap(),
            "[id] = 7 AND [day] = CONVERT(date, N'2024-01-02', 23) \
             AND [moment] = CONVERT(datetime2(7), N'2024-01-02 03:04:05', 121) \
             AND [ratio] = 1.5"
        );

        for (value, dialect) in [
            (CellValue::Null, Dialect::Postgres),
            (CellValue::Null, Dialect::TSql),
            (
                CellValue::Bytes(Arc::from([1u8, 2u8].as_slice())),
                Dialect::Postgres,
            ),
            (CellValue::Float(f64::NAN), Dialect::Postgres),
            (CellValue::Float(f64::INFINITY), Dialect::TSql),
            (CellValue::text("a\\b"), Dialect::Postgres),
            (CellValue::text("a\0b"), Dialect::TSql),
        ] {
            assert!(
                key_predicate(&[("col", "text", &value)], dialect).is_err(),
                "expected rejection for {value:?}"
            );
        }
    }

    #[test]
    fn mysql_single_table_queries_use_backticks_and_string_double_quotes() {
        let parsed = single_table_select(
            "SELECT * FROM `shop`.`or``der` -- all\nWHERE `a` = \"x\" # done\nLIMIT 5, 10",
            Dialect::MySql,
        )
        .unwrap();
        assert_eq!(parsed.schema.as_deref(), Some("shop"));
        assert_eq!(parsed.table, "or`der");

        // Table names are case-sensitive on most servers, so they are not folded.
        let bare = single_table_select("SELECT a--1 FROM Users", Dialect::MySql).unwrap();
        assert_eq!(bare.table, "Users");

        for sql in [
            "SELECT * FROM \"users\"",
            "SELECT * FROM users /*! WHERE 1 */",
            r"SELECT * FROM users WHERE a = 'x\'y'",
            "SELECT * FROM `users",
        ] {
            assert!(single_table_select(sql, Dialect::MySql).is_err(), "{sql}");
        }
    }

    #[test]
    fn mysql_filters_are_composed_and_stay_read_only() {
        let sql = compose_filter(
            "SELECT * FROM `müşteri` WHERE id > 1 LIMIT 10",
            "name LIKE 'a%' # note",
            Dialect::MySql,
        )
        .unwrap();
        assert_eq!(
            sql,
            "SELECT * FROM `müşteri` WHERE (\nid > 1\n) AND (\nname LIKE 'a%' # note\n) LIMIT 10"
        );
        for filter in ["1; DELETE FROM t", "1 /*! OR 1 */", "'open"] {
            assert!(
                compose_filter("SELECT * FROM t", filter, Dialect::MySql).is_err(),
                "{filter}"
            );
        }
    }

    #[test]
    fn mysql_key_predicates_and_literals_are_quoted() {
        let text = CellValue::text("it's");
        let flag = CellValue::Bool(true);
        assert_eq!(
            key_predicate(
                &[("co`de", "varchar(5)", &text), ("on", "tinyint(1)", &flag)],
                Dialect::MySql
            )
            .unwrap(),
            "`co``de` = 'it''s' AND `on` = 1"
        );
        assert_eq!(mysql_literal(r"a\'b"), r"'a\\''b'");
    }

    #[test]
    fn mysql_member_positions_are_not_values() {
        for (sql_type, text) in [
            ("enum('a','b')", "2"),
            ("ENUM('a','b')", " +2 "),
            ("enum('a','b')", "0"),
            ("set('x','y')", "3"),
            ("enum('it''2''s','12')", "2"),
            ("enum('a,''2'',b')", "2"),
        ] {
            assert!(is_mysql_member_index(sql_type, text), "{sql_type}: {text}");
        }
        for (sql_type, text) in [
            ("enum('a','b')", "b"),
            ("enum('a','b')", ""),
            ("enum('1','2')", "2"),
            ("enum('1','2')", "2 "),
            ("set('1','2')", "1,2"),
            ("varchar(10)", "2"),
        ] {
            assert!(!is_mysql_member_index(sql_type, text), "{sql_type}: {text}");
        }
    }

    #[test]
    fn mysql_updates_write_numbers_bare_and_bind_text() {
        let column = |name: &str, sql_type: &str, class| {
            Some(EditColumn {
                name: name.to_string(),
                sql_type: sql_type.to_string(),
                class,
                nullable: true,
                editable: Ok(()),
                comparable: true,
            })
        };
        let target = EditTarget {
            dialect: Dialect::MySql,
            database: None,
            schema: "shop".to_string(),
            table: "users".to_string(),
            columns: vec![
                column("id", "bigint unsigned", ValueClass::Integer),
                column("active", "bit(1)", ValueClass::Integer),
                column("price", "decimal(10,2)", ValueClass::Decimal),
                column("name", "varchar(10)", ValueClass::Text),
                column("born", "date", ValueClass::Temporal),
            ],
            key: vec![0],
        };
        let row = RowEdit {
            key: vec![CellValue::text("18446744073709551615")],
            cells: vec![
                cell(1, CellValue::Int(0), "1"),
                cell(2, CellValue::text("-1.50"), "1e3"),
                cell(3, CellValue::text("7"), "8"),
                cell(4, CellValue::text("0000-00-00"), "2026-12-27"),
            ],
        };
        let update = build_update(&target, &row).unwrap();
        let (sql, params) = update.parameterized();
        assert_eq!(
            sql,
            "UPDATE `shop`.`users` SET `active` = 1, `price` = ?, `name` = ?, `born` = ? \
             WHERE `id` = 18446744073709551615 AND `active` = 0 AND `price` = -1.50 \
             AND CAST(CONVERT(`name` USING utf8mb4) AS BINARY) = CAST(? AS BINARY) AND `born` = 0"
        );
        let expected = ["1e3", "8", "2026-12-27", "7"].map(CellValue::text);
        assert_eq!(params, expected);
        assert!(
            update
                .preview_sql()
                .contains("`price` = '1e3', `name` = '8'")
        );

        for value in ["1.5", "true", "1 OR 1", "1;", "-", "0x1", "١"] {
            let row = RowEdit {
                key: vec![CellValue::Int(1)],
                cells: vec![cell(1, CellValue::Int(0), value)],
            };
            assert!(build_update(&target, &row).is_err(), "{value}");
        }
        for value in ["", "1.", ".5", "1.5.2", "1 OR 1", "--1"] {
            assert_eq!(
                mysql_bare_literal(ValueClass::Decimal, value),
                None,
                "{value}"
            );
        }
        assert_eq!(mysql_bare_literal(ValueClass::Temporal, "00:00:00"), None);
    }
}
