//! Agent-scope resolution, read-only SQL validation, function allowlist and policy helpers.

use kestrel_core::clickhouse_lex::{ClickHouseSpanKind, scan_clickhouse_span};
use kestrel_core::mysql_lex::{MySqlSpanKind, MySqlWordKind, scan_mysql_span, scan_mysql_word};
use kestrel_core::{
    AgentPolicy, AgentScope, Dialect, Environment, ScopedConnection, ServiceKind,
    ensure_read_only_dialect, split_batches,
};

/// Resolves an alias strictly against the run's single-environment scope.
pub(crate) fn resolve_connection(
    scope: &AgentScope,
    alias: &str,
) -> Result<ScopedConnection, String> {
    let alias = alias.trim();
    if alias.is_empty() {
        return Err("connection alias must not be empty".to_string());
    }
    let Some(scoped) = scope
        .connections
        .iter()
        .find(|connection| connection.alias == alias)
    else {
        let available = if scope.connections.is_empty() {
            "(none)".to_string()
        } else {
            scope
                .connections
                .iter()
                .map(|connection| connection.alias.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(format!(
            "unknown connection alias `{alias}`; available aliases in scope: {available}"
        ));
    };
    if scoped.profile.environment != scope.environment {
        return Err(format!(
            "connection `{alias}` is outside the active {} environment scope",
            scope.environment
        ));
    }
    Ok(scoped.clone())
}

/// SQL dialect for a service kind, or `None` when the kind has no SQL capability.
pub(crate) fn dialect_for_kind(kind: ServiceKind) -> Option<Dialect> {
    match kind {
        ServiceKind::Postgres => Some(Dialect::Postgres),
        ServiceKind::Mssql => Some(Dialect::TSql),
        ServiceKind::MySql => Some(Dialect::MySql),
        ServiceKind::ClickHouse => Some(Dialect::ClickHouse),
        _ => None,
    }
}

/// Connections that belong to the scope's active environment.
pub(crate) fn in_scope_connections(scope: &AgentScope) -> impl Iterator<Item = &ScopedConnection> {
    scope
        .connections
        .iter()
        .filter(move |connection| connection.profile.environment == scope.environment)
}

/// Whether any connection in scope supports SQL.
pub(crate) fn scope_has_sql(scope: &AgentScope) -> bool {
    in_scope_connections(scope)
        .any(|connection| dialect_for_kind(connection.profile.kind).is_some())
}

/// Whether any connection in scope is of `kind`.
pub(crate) fn scope_has_kind(scope: &AgentScope, kind: ServiceKind) -> bool {
    in_scope_connections(scope).any(|connection| connection.profile.kind == kind)
}

/// Rejects row-returning operations when the policy forbids sending row values.
pub(crate) fn ensure_row_values_allowed(
    policy: &AgentPolicy,
    operation: &str,
) -> Result<(), String> {
    if policy.never_send_row_values {
        return Err(format!(
            "{operation} is blocked because this conversation is configured to never send row \
             values to the AI model. Use metadata-only tools (sql_search_schema, sql_describe, \
             sql_explain, sql_activity, mongo_list_databases, mongo_list_collections, \
             mongo_list_indexes) or propose SQL with sql_propose instead."
        ));
    }
    Ok(())
}

/// Whether a Prod probe needs explicit user approval once row values are policy-allowed.
pub(crate) fn requires_prod_approval(environment: Environment) -> bool {
    environment == Environment::Prod
}

/// Best-effort classification of database permission errors (for example missing SHOWPLAN).
pub(crate) fn is_permission_denied_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("permission")
        || lower.contains("not authorized")
        || lower.contains("access denied")
        || lower.contains("command denied")
        || lower.contains("insufficient privilege")
        || lower.contains("must be owner")
        || lower.contains("showplan")
        || lower.contains("sql server error 262")
        || lower.contains("42501")
}

/// Validates that `sql` is exactly one statement.
pub(crate) fn validate_single_statement(sql: &str, dialect: Dialect) -> Result<(), String> {
    if sql.trim().is_empty() {
        return Err("SQL must not be empty".to_string());
    }
    if dialect == Dialect::TSql && split_batches(sql).len() > 1 {
        return Err(
            "SQL must be a single statement (T-SQL GO batch separators are not allowed)"
                .to_string(),
        );
    }
    let tokens = tokenize(sql, dialect);
    let mut segments = 0usize;
    let mut current_has_token = false;
    for token in &tokens {
        if token.kind == TokenKind::Semicolon {
            if current_has_token {
                segments += 1;
                current_has_token = false;
            }
        } else {
            current_has_token = true;
        }
    }
    if current_has_token {
        segments += 1;
    }
    if segments == 0 {
        return Err("SQL must not be empty".to_string());
    }
    if segments > 1 {
        return Err(
            "SQL must contain exactly one statement; multiple statements separated by `;` are \
             not allowed"
                .to_string(),
        );
    }
    Ok(())
}

/// Validates that `sql` is a safe, single-statement read-only probe.
pub(crate) fn validate_probe_sql(sql: &str, dialect: Dialect) -> Result<(), String> {
    validate_single_statement(sql, dialect)?;
    let tokens = tokenize(sql, dialect);
    let Some(first) = tokens.first() else {
        return Err("SQL must not be empty".to_string());
    };
    if first.kind != TokenKind::Ident
        || first.quoted
        || !matches!(first.text.to_ascii_uppercase().as_str(), "SELECT" | "WITH")
    {
        return Err("SQL probes must start with SELECT or WITH".to_string());
    }
    ensure_read_only_dialect(sql, dialect)
        .map_err(|err| format!("SQL is not allowed in read-only probes: {err}"))?;
    validate_qualified_names(&tokens)?;
    match dialect {
        Dialect::MySql => {
            validate_unqualified_table_names(&tokens, &["information_schema"], None, "MySQL")?
        }
        Dialect::ClickHouse => {
            validate_unqualified_table_names(
                &tokens,
                &["system"],
                Some(CLICKHOUSE_SAFE_SYSTEM_TABLES),
                "ClickHouse",
            )?;
            validate_clickhouse_references(&tokens)?;
        }
        _ => {}
    }
    validate_functions(&tokens, dialect)?;
    Ok(())
}

fn validate_qualified_names(tokens: &[Token]) -> Result<(), String> {
    let mut index = 0usize;
    while index < tokens.len() {
        if tokens[index].kind != TokenKind::Ident {
            index += 1;
            continue;
        }
        let mut cursor = index + 1;
        let mut dots = 0usize;
        while cursor < tokens.len() && tokens[cursor].kind == TokenKind::Dot {
            dots += 1;
            cursor += 1;
            if cursor < tokens.len() && tokens[cursor].kind == TokenKind::Ident {
                cursor += 1;
            } else if cursor < tokens.len() && tokens[cursor].kind == TokenKind::Dot {
                // An omitted qualifier such as `db..table` still names another database.
                continue;
            } else {
                break;
            }
        }
        if dots >= 2 {
            return Err(
                "schema/catalog-qualified names with more than two parts are not allowed in \
                 read-only SQL probes; address a single object within the active database"
                    .to_string(),
            );
        }
        index = if cursor > index { cursor } else { index + 1 };
    }
    Ok(())
}

/// ClickHouse system tables that Copilot probes may read.
///
/// Query/event log tables (`query_log`, `processes`, `session_log`, ...) can contain SQL text and
/// values from other databases, so they are intentionally absent.
const CLICKHOUSE_SAFE_SYSTEM_TABLES: &[&str] = &[
    "TABLES",
    "COLUMNS",
    "DATABASES",
    "PARTS",
    "PARTITIONS",
    "DICTIONARIES",
    "FUNCTIONS",
    "SETTINGS",
    "FORMATS",
    "DATA_TYPE_FAMILIES",
    "ENGINES",
    "TABLE_ENGINES",
    "MERGERTREE_SETTINGS",
    "USERS",
    "ROLES",
    "QUOTAS",
    "ROW_POLICIES",
    "GRANTS",
];

/// Rejects table references that leave the active database in engines without a schema level.
///
/// MySQL and ClickHouse have no schema level, so a two-part table name already leaves the active
/// database, which is what the three-part rule prevents for the other dialects. Two-part column
/// names such as `orders.id` stay allowed, and so are the metadata schemas in `metadata_schemas`;
/// when `allowed_tables` is set, metadata tables outside that allowlist are rejected too.
fn validate_unqualified_table_names(
    tokens: &[Token],
    metadata_schemas: &[&str],
    allowed_tables: Option<&[&str]>,
    dialect_name: &str,
) -> Result<(), String> {
    /// Parsing state of one parenthesis level.
    #[derive(Clone, Copy, Default)]
    struct Level {
        in_select: bool,
        in_from: bool,
        expects_table: bool,
        after_in_paren: bool,
        has_comma: bool,
    }

    let mut outer = Vec::new();
    let mut level = Level {
        // Probes start with SELECT or WITH. Starting in select mode also lets ClickHouse
        // `WITH ... FROM ... SELECT ...` and parenthesized `(FROM ...)` queries be checked.
        in_select: true,
        ..Level::default()
    };
    let mut index = 0usize;
    while let Some(token) = tokens.get(index) {
        index += 1;
        match token.kind {
            TokenKind::LParen => {
                let previous = index.checked_sub(2).and_then(|before| tokens.get(before));
                let is_from_function = previous.is_some_and(|previous| {
                    previous.kind == TokenKind::Ident
                        && !previous.quoted
                        && matches!(
                            previous.text.to_ascii_uppercase().as_str(),
                            "EXTRACT" | "TRIM" | "SUBSTRING" | "POSITION" | "OVERLAY"
                        )
                });
                let after_in = previous.is_some_and(|previous| {
                    previous.kind == TokenKind::Ident
                        && !previous.quoted
                        && previous.text.eq_ignore_ascii_case("IN")
                });
                outer.push(level);
                level = Level {
                    in_select: level.in_select && !is_from_function,
                    in_from: level.expects_table,
                    expects_table: level.expects_table,
                    after_in_paren: after_in || level.after_in_paren,
                    has_comma: false,
                };
                continue;
            }
            TokenKind::RParen => {
                level = outer.pop().unwrap_or_default();
                level.expects_table = false;
                continue;
            }
            TokenKind::Comma => {
                level.expects_table = level.in_from;
                level.has_comma = true;
                continue;
            }
            // The ODBC form `{ OJ database.table ... }` hides a table reference.
            TokenKind::Other if token.text == "{" => {
                return Err("`{ ... }` escapes are not allowed in read-only SQL probes".to_string());
            }
            _ => {}
        }

        let previous = index.checked_sub(2).map(|before| &tokens[before]);
        // After a dot every word is a name, as in `orders.limit`.
        let is_member = previous.is_some_and(|token| token.kind == TokenKind::Dot);
        if token.kind == TokenKind::Ident && !token.quoted && !is_member {
            match token.text.to_ascii_uppercase().as_str() {
                "SELECT" => {
                    level = Level {
                        in_select: true,
                        ..Level::default()
                    };
                    continue;
                }
                // `FROM` also appears inside calls such as `EXTRACT(YEAR FROM created_at)`.
                "FROM" if !level.in_select => continue,
                "FROM" | "JOIN" | "STRAIGHT_JOIN" | "TABLE" => {
                    level.in_from = true;
                    level.expects_table = true;
                    continue;
                }
                // `WHERE id IN database.table` names a table after IN; expressions after IN are
                // parenthesized and handled without treating their columns as table names.
                "IN" => {
                    if tokens
                        .get(index)
                        .is_some_and(|next| next.kind == TokenKind::Ident)
                    {
                        level.expects_table = true;
                    }
                    continue;
                }
                // The index hint `USE INDEX FOR ORDER BY (...)` does not end the table list.
                "GROUP" | "ORDER"
                    if previous.is_some_and(|token| {
                        !token.quoted && token.text.eq_ignore_ascii_case("for")
                    }) =>
                {
                    continue;
                }
                "WHERE" | "GROUP" | "HAVING" | "ORDER" | "LIMIT" => {
                    level.in_from = false;
                    level.expects_table = false;
                    continue;
                }
                _ => {}
            }
        }

        if level.after_in_paren
            && !level.has_comma
            && token.kind == TokenKind::Ident
            && !is_member
            && tokens
                .get(index)
                .is_some_and(|next| next.kind == TokenKind::Dot)
        {
            let mut cursor = index;
            while tokens
                .get(cursor)
                .is_some_and(|next| next.kind == TokenKind::Dot)
            {
                cursor += 1;
                if tokens
                    .get(cursor)
                    .is_some_and(|next| next.kind == TokenKind::Ident)
                {
                    cursor += 1;
                } else {
                    break;
                }
            }
            if tokens
                .get(cursor)
                .is_some_and(|next| next.kind == TokenKind::RParen)
            {
                level.expects_table = true;
            }
        }

        if !level.expects_table || token.kind != TokenKind::Ident {
            continue;
        }
        level.expects_table = false;
        let qualified = tokens
            .get(index)
            .is_some_and(|next| next.kind == TokenKind::Dot);
        let is_metadata = metadata_schemas
            .iter()
            .any(|schema| token.text.eq_ignore_ascii_case(schema));
        if qualified && !is_metadata {
            return Err(format!(
                "`{}` names another database in {dialect_name}; use unqualified table names and \
                 pass the `database` argument to query a different database",
                token.text
            ));
        }
        if qualified && let Some(allowed) = allowed_tables {
            let table = tokens
                .get(index + 1)
                .map(|next| next.text.as_str())
                .unwrap_or_default();
            if !allowed
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(table))
            {
                return Err(format!(
                    "`{}.{table}` is not an allowed metadata table in {dialect_name} read-only \
                     SQL probes",
                    token.text
                ));
            }
        }
    }
    Ok(())
}

fn is_clickhouse_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\u{180E}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'
    )
}

/// Fails closed for ClickHouse probes: every `a.b` reference must use a table name, table alias,
/// or CTE defined by the probe, or an allowlisted `system` table. This rejects cross-database
/// references hidden behind clause-keyword aliases, nested `FROM`-first subqueries, or function
/// calls such as `in(...)` without relying on tracking every table-list position.
fn validate_clickhouse_references(tokens: &[Token]) -> Result<(), String> {
    let mut known = Vec::new();
    collect_clickhouse_cte_names(tokens, &mut known);
    collect_clickhouse_relation_names(tokens, &mut known);
    for window in tokens.windows(3) {
        if window[0].kind != TokenKind::Ident
            || window[1].kind != TokenKind::Dot
            || window[2].kind != TokenKind::Ident
        {
            continue;
        }
        let qualifier = &window[0].text;
        let member = &window[2].text;
        let known_relation = known
            .iter()
            .any(|name| name.eq_ignore_ascii_case(qualifier));
        let safe_system = qualifier.eq_ignore_ascii_case("system")
            && CLICKHOUSE_SAFE_SYSTEM_TABLES
                .iter()
                .any(|table| table.eq_ignore_ascii_case(member));
        if !known_relation && !safe_system {
            return Err(format!(
                "`{qualifier}.{member}` is not allowed in ClickHouse read-only SQL probes; qualify \
                 columns only through table aliases, CTEs, or allowed system tables"
            ));
        }
    }
    Ok(())
}

fn collect_clickhouse_cte_names(tokens: &[Token], known: &mut Vec<String>) {
    for index in 2..tokens.len().saturating_sub(1) {
        let token = &tokens[index];
        if token.kind != TokenKind::Ident || token.quoted || !token.text.eq_ignore_ascii_case("AS")
        {
            continue;
        }
        if tokens.get(index + 1).map(|next| next.kind) != Some(TokenKind::LParen) {
            continue;
        }
        let Some(name) = tokens.get(index - 1) else {
            continue;
        };
        if name.kind != TokenKind::Ident {
            continue;
        }
        let Some(introducer) = tokens.get(index - 2) else {
            continue;
        };
        let introduced = introducer.kind == TokenKind::Comma
            || (introducer.kind == TokenKind::Ident
                && !introducer.quoted
                && introducer.text.eq_ignore_ascii_case("WITH"));
        if introduced {
            known.push(name.text.clone());
        }
    }
}

#[derive(Clone, Copy, Default)]
struct ClickHouseRelationLevel {
    in_from: bool,
    expect_table: bool,
    after_table: bool,
}

fn is_clickhouse_relation_boundary(token: &Token) -> bool {
    if token.quoted {
        return false;
    }
    matches!(
        token.text.to_ascii_uppercase().as_str(),
        "WHERE"
            | "PREWHERE"
            | "GROUP"
            | "HAVING"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "SETTINGS"
            | "FORMAT"
            | "UNION"
            | "QUALIFY"
            | "WINDOW"
            | "SAMPLE"
            | "JOIN"
            | "STRAIGHT_JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "CROSS"
            | "OUTER"
            | "ARRAY"
            | "ASOF"
            | "ANY"
            | "ALL"
            | "ON"
            | "USING"
            | "FINAL"
            | "AS"
            | "SELECT"
            | "FROM"
    )
}

fn collect_clickhouse_relation_names(tokens: &[Token], known: &mut Vec<String>) {
    let mut stack: Vec<ClickHouseRelationLevel> = Vec::new();
    let mut level = ClickHouseRelationLevel::default();
    let mut index = 0usize;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::LParen => {
                stack.push(ClickHouseRelationLevel {
                    in_from: level.in_from,
                    expect_table: false,
                    after_table: level.after_table || level.expect_table,
                });
                level = ClickHouseRelationLevel::default();
                index += 1;
                continue;
            }
            TokenKind::RParen => {
                level = stack.pop().unwrap_or_default();
                index += 1;
                continue;
            }
            TokenKind::Comma => {
                if level.in_from {
                    level.expect_table = true;
                    level.after_table = false;
                }
                index += 1;
                continue;
            }
            _ => {}
        }
        let previous_is_dot = index
            .checked_sub(1)
            .and_then(|previous| tokens.get(previous))
            .is_some_and(|previous| previous.kind == TokenKind::Dot);
        if level.expect_table && token.kind == TokenKind::Ident {
            let qualified = tokens
                .get(index + 1)
                .is_some_and(|next| next.kind == TokenKind::Dot)
                && tokens
                    .get(index + 2)
                    .is_some_and(|next| next.kind == TokenKind::Ident);
            if qualified {
                index += 3;
            } else {
                known.push(token.text.clone());
                index += 1;
            }
            level.expect_table = false;
            level.after_table = true;
            continue;
        }
        if level.after_table && token.kind == TokenKind::Ident && !previous_is_dot {
            if !token.quoted && token.text.eq_ignore_ascii_case("AS") {
                if let Some(alias) = tokens.get(index + 1)
                    && alias.kind == TokenKind::Ident
                {
                    known.push(alias.text.clone());
                    index += 2;
                } else {
                    index += 1;
                }
                level.after_table = false;
                continue;
            }
            if !is_clickhouse_relation_boundary(token) {
                known.push(token.text.clone());
                level.after_table = false;
                index += 1;
                continue;
            }
            level.after_table = false;
        }
        if token.kind == TokenKind::Ident && !token.quoted && !previous_is_dot {
            match token.text.to_ascii_uppercase().as_str() {
                "FROM" | "JOIN" | "STRAIGHT_JOIN" => {
                    if !level.expect_table {
                        level.in_from = true;
                        level.expect_table = true;
                        level.after_table = false;
                    }
                }
                "WHERE" | "PREWHERE" | "GROUP" | "HAVING" | "ORDER" | "LIMIT" | "OFFSET"
                | "SETTINGS" | "FORMAT" | "UNION" | "QUALIFY" | "WINDOW" | "SAMPLE" => {
                    level.in_from = false;
                    level.expect_table = false;
                    level.after_table = false;
                }
                "ON" | "USING" => {
                    level.expect_table = false;
                    level.after_table = false;
                }
                _ => {}
            }
        }
        index += 1;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Ident,
    LParen,
    RParen,
    Dot,
    Semicolon,
    Comma,
    Other,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    text: String,
    quoted: bool,
}

fn tokenize(sql: &str, dialect: Dialect) -> Vec<Token> {
    let chars: Vec<char> = sql.chars().collect();
    let offsets: Vec<usize> = sql.char_indices().map(|(offset, _)| offset).collect();
    let mut tokens = Vec::new();
    let mut index = 0usize;

    while index < chars.len() {
        let current = chars[index];
        if dialect == Dialect::MySql
            && let Some((kind, end)) = scan_mysql_word(sql.as_bytes(), offsets[index])
        {
            let word = &sql[offsets[index]..end];
            if kind == MySqlWordKind::Name {
                for (position, name) in word.split('.').enumerate() {
                    if position > 0 {
                        tokens.push(Token {
                            kind: TokenKind::Dot,
                            text: ".".to_string(),
                            quoted: false,
                        });
                    }
                    tokens.push(Token {
                        kind: TokenKind::Ident,
                        text: name.to_string(),
                        quoted: false,
                    });
                }
            } else {
                // The read-only guard rejects broken numbers.
                tokens.push(Token {
                    kind: TokenKind::Other,
                    text: word.to_string(),
                    quoted: false,
                });
            }
            index = offsets.partition_point(|offset| *offset < end);
            continue;
        }
        if current.is_whitespace()
            || (dialect == Dialect::ClickHouse && is_clickhouse_whitespace(current))
        {
            index += 1;
            continue;
        }
        if dialect == Dialect::ClickHouse
            && let Some(span) = scan_clickhouse_span(sql.as_bytes(), offsets[index])
        {
            let start = offsets[index];
            match span.kind {
                ClickHouseSpanKind::Comment => {
                    // Broken or ambiguous regions are rejected by the read-only guard.
                    if span.end <= start {
                        index += 1;
                    } else {
                        index = offsets.partition_point(|offset| *offset < span.end);
                    }
                    continue;
                }
                ClickHouseSpanKind::String => {
                    index = offsets.partition_point(|offset| *offset < span.end);
                    continue;
                }
                ClickHouseSpanKind::QuotedIdent => {
                    let content_end = span.end.saturating_sub(usize::from(span.closed));
                    let content = sql
                        .get(start + 1..content_end)
                        .unwrap_or_default()
                        .to_string();
                    tokens.push(Token {
                        kind: TokenKind::Ident,
                        text: content,
                        quoted: true,
                    });
                    index = offsets.partition_point(|offset| *offset < span.end);
                    continue;
                }
            }
        }
        if dialect == Dialect::MySql
            && let Some(span) = scan_mysql_span(sql.as_bytes(), offsets[index])
        {
            if span.kind == MySqlSpanKind::ExecutableComment {
                // The server runs the body, so it is tokenized as code.
                index += "/*!".len();
                continue;
            }
            if span.kind == MySqlSpanKind::QuotedIdent {
                let end = span.end - usize::from(span.closed);
                tokens.push(Token {
                    kind: TokenKind::Ident,
                    text: sql[offsets[index] + 1..end].replace("``", "`"),
                    quoted: true,
                });
            }
            index = offsets.partition_point(|offset| *offset < span.end);
            continue;
        }
        if current == '-' && chars.get(index + 1) == Some(&'-') {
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
            continue;
        }
        if current == '\'' {
            index += 1;
            while index < chars.len() {
                if chars[index] == '\'' {
                    if chars.get(index + 1) == Some(&'\'') {
                        index += 2;
                    } else {
                        index += 1;
                        break;
                    }
                } else {
                    index += 1;
                }
            }
            continue;
        }
        if current == '"' {
            index += 1;
            let mut content = String::new();
            while index < chars.len() {
                if chars[index] == '"' {
                    if chars.get(index + 1) == Some(&'"') {
                        content.push('"');
                        index += 2;
                    } else {
                        index += 1;
                        break;
                    }
                } else {
                    content.push(chars[index]);
                    index += 1;
                }
            }
            tokens.push(Token {
                kind: TokenKind::Ident,
                text: content,
                quoted: true,
            });
            continue;
        }
        if current == '[' && dialect == Dialect::TSql {
            index += 1;
            let mut content = String::new();
            while index < chars.len() {
                if chars[index] == ']' {
                    if chars.get(index + 1) == Some(&']') {
                        content.push(']');
                        index += 2;
                    } else {
                        index += 1;
                        break;
                    }
                } else {
                    content.push(chars[index]);
                    index += 1;
                }
            }
            tokens.push(Token {
                kind: TokenKind::Ident,
                text: content,
                quoted: true,
            });
            continue;
        }
        if current == '$'
            && dialect == Dialect::Postgres
            && let Some(delimiter_len) = dollar_quote_delimiter_len(&chars[index..])
        {
            let delimiter = &chars[index..index + delimiter_len];
            index += delimiter_len;
            while index < chars.len() {
                if index + delimiter.len() <= chars.len()
                    && &chars[index..index + delimiter.len()] == delimiter
                {
                    index += delimiter.len();
                    break;
                }
                index += 1;
            }
            continue;
        }
        if current.is_alphabetic() || matches!(current, '_' | '@' | '#' | '$') {
            let start = index;
            index += 1;
            // In MySQL only variables such as `@limit` get here, and `#` starts a comment.
            while index < chars.len()
                && (chars[index].is_alphanumeric()
                    || matches!(chars[index], '_' | '$' | '@')
                    || (chars[index] == '#'
                        && !matches!(dialect, Dialect::MySql | Dialect::ClickHouse)))
            {
                index += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Ident,
                text: chars[start..index].iter().collect(),
                quoted: false,
            });
            continue;
        }
        if current.is_ascii_digit() {
            let start = index;
            index += 1;
            while index < chars.len()
                && (chars[index].is_ascii_alphanumeric() || chars[index] == '.')
            {
                index += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Other,
                text: chars[start..index].iter().collect(),
                quoted: false,
            });
            continue;
        }

        let kind = match current {
            '(' => TokenKind::LParen,
            ')' => TokenKind::RParen,
            '.' => TokenKind::Dot,
            ';' => TokenKind::Semicolon,
            ',' => TokenKind::Comma,
            _ => TokenKind::Other,
        };
        tokens.push(Token {
            kind,
            text: current.to_string(),
            quoted: false,
        });
        index += 1;
    }

    tokens
}

fn find_matching_paren(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// Marks the `(` of `WITH name (col, ...) AS (...)` CTE column lists so their header identifier
/// is not mistaken for a function call.
fn cte_column_lists(tokens: &[Token]) -> std::collections::HashSet<usize> {
    let mut lists = std::collections::HashSet::new();
    let Some(first) = tokens.first() else {
        return lists;
    };
    if first.kind != TokenKind::Ident || first.quoted || !first.text.eq_ignore_ascii_case("with") {
        return lists;
    }
    let mut index = 1usize;
    if tokens.get(index).is_some_and(|token| {
        token.kind == TokenKind::Ident
            && !token.quoted
            && token.text.eq_ignore_ascii_case("recursive")
    }) {
        index += 1;
    }
    while let Some(name) = tokens.get(index) {
        if name.kind != TokenKind::Ident {
            break;
        }
        index += 1;
        if tokens
            .get(index)
            .is_some_and(|token| token.kind == TokenKind::LParen)
        {
            let Some(close) = find_matching_paren(tokens, index) else {
                break;
            };
            lists.insert(index);
            index = close + 1;
        }
        let Some(as_token) = tokens.get(index) else {
            break;
        };
        if as_token.kind != TokenKind::Ident
            || as_token.quoted
            || !as_token.text.eq_ignore_ascii_case("as")
        {
            break;
        }
        index += 1;
        while tokens.get(index).is_some_and(|token| {
            token.kind == TokenKind::Ident
                && !token.quoted
                && (token.text.eq_ignore_ascii_case("not")
                    || token.text.eq_ignore_ascii_case("materialized"))
        }) {
            index += 1;
        }
        if !tokens
            .get(index)
            .is_some_and(|token| token.kind == TokenKind::LParen)
        {
            break;
        }
        let Some(close) = find_matching_paren(tokens, index) else {
            break;
        };
        index = close + 1;
        if tokens
            .get(index)
            .is_some_and(|token| token.kind == TokenKind::Comma)
        {
            index += 1;
            continue;
        }
        break;
    }
    lists
}

fn dollar_quote_delimiter_len(rest: &[char]) -> Option<usize> {
    if rest.first() != Some(&'$') {
        return None;
    }
    match rest.get(1) {
        Some('$') => Some(2),
        Some(&next) if next.is_alphabetic() || next == '_' => {
            let mut index = 2;
            while let Some(&current) = rest.get(index) {
                if current.is_alphanumeric() || current == '_' {
                    index += 1;
                } else {
                    break;
                }
            }
            (rest.get(index) == Some(&'$')).then_some(index + 1)
        }
        _ => None,
    }
}

fn validate_functions(tokens: &[Token], dialect: Dialect) -> Result<(), String> {
    let cte_lists = cte_column_lists(tokens);
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != TokenKind::LParen || index == 0 || cte_lists.contains(&index) {
            continue;
        }
        let prev = &tokens[index - 1];
        if prev.kind != TokenKind::Ident {
            continue;
        }

        let mut chain = vec![prev];
        let mut cursor = index - 1;
        while cursor >= 2
            && tokens[cursor - 1].kind == TokenKind::Dot
            && tokens[cursor - 2].kind == TokenKind::Ident
        {
            chain.push(&tokens[cursor - 2]);
            cursor -= 2;
        }
        chain.reverse();
        let function = chain[chain.len() - 1];
        let function_upper = function.text.to_ascii_uppercase();

        if chain.len() == 1
            && !function.quoted
            && (CLAUSE_KEYWORDS_BEFORE_PAREN.contains(&function_upper.as_str())
                || SQL_TYPE_NAMES.contains(&function_upper.as_str()))
        {
            continue;
        }
        if SQL_TYPE_NAMES.contains(&function_upper.as_str())
            && chain[..chain.len() - 1].iter().all(|part| {
                SAFE_FUNCTION_SCHEMAS.contains(&part.text.to_ascii_uppercase().as_str())
            })
            && chain.len() > 1
        {
            continue;
        }

        let allowed_function = ALLOWED_FUNCTIONS.contains(&function_upper.as_str())
            || (dialect == Dialect::MySql
                && MYSQL_ALLOWED_FUNCTIONS.contains(&function_upper.as_str()))
            || (dialect == Dialect::ClickHouse
                && CLICKHOUSE_ALLOWED_FUNCTIONS.contains(&function_upper.as_str()));
        let safe_qualifier = chain.len() == 1
            || chain[..chain.len() - 1].iter().all(|part| {
                SAFE_FUNCTION_SCHEMAS.contains(&part.text.to_ascii_uppercase().as_str())
            });
        if allowed_function && safe_qualifier {
            continue;
        }

        let full_name = chain
            .iter()
            .map(|part| part.text.as_str())
            .collect::<Vec<_>>()
            .join(".");
        return Err(format!(
            "function `{full_name}` is not allowed in read-only SQL probes; rewrite the query \
             using only safe read-only functions"
        ));
    }
    Ok(())
}

const SAFE_FUNCTION_SCHEMAS: &[&str] = &["PG_CATALOG", "SYS"];

const CLAUSE_KEYWORDS_BEFORE_PAREN: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "IN",
    "EXISTS",
    "ANY",
    "ALL",
    "SOME",
    "ON",
    "USING",
    "AS",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "CASE",
    "VALUES",
    "OVER",
    "FILTER",
    "WITHIN",
    "GROUP",
    "ORDER",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "OUTER",
    "LATERAL",
    "APPLY",
    "TOP",
    "WITH",
    "DISTINCT",
    "PARTITION",
    "BETWEEN",
    "LIKE",
    "ILIKE",
    "SIMILAR",
    "IS",
    "ARRAY",
    "ROW",
    "TABLE",
    "WINDOW",
    "RETURNING",
];

const SQL_TYPE_NAMES: &[&str] = &[
    "SMALLINT",
    "INTEGER",
    "INT",
    "BIGINT",
    "DECIMAL",
    "DEC",
    "NUMERIC",
    "REAL",
    "DOUBLE",
    "FLOAT",
    "MONEY",
    "SMALLMONEY",
    "CHAR",
    "CHARACTER",
    "VARCHAR",
    "NVARCHAR",
    "NCHAR",
    "TEXT",
    "BINARY",
    "VARBINARY",
    "IMAGE",
    "DATE",
    "TIME",
    "DATETIME",
    "DATETIME2",
    "DATETIMEOFFSET",
    "SMALLDATETIME",
    "TIMESTAMP",
    "TIMESTAMPTZ",
    "BIT",
    "UNIQUEIDENTIFIER",
    "XML",
    "JSON",
    "JSONB",
    "BYTEA",
    "BOOLEAN",
    "BOOL",
    "UUID",
    "INTERVAL",
    "SERIAL",
    "BIGSERIAL",
    "SMALLSERIAL",
    "INT2",
    "INT4",
    "INT8",
    "FLOAT4",
    "FLOAT8",
    "BPCHAR",
    "CITEXT",
    "INET",
    "CIDR",
    "MACADDR",
    "NATIONAL",
    "FIXED",
];

const ALLOWED_FUNCTIONS: &[&str] = &[
    // Aggregates and window functions.
    "COUNT",
    "COUNT_BIG",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "STRING_AGG",
    "ARRAY_AGG",
    "JSON_AGG",
    "JSONB_AGG",
    "JSON_OBJECT_AGG",
    "JSONB_OBJECT_AGG",
    "JSON_ARRAYAGG",
    "JSON_OBJECTAGG",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "VARIANCE",
    "VAR_POP",
    "VAR_SAMP",
    "BOOL_AND",
    "BOOL_OR",
    "BIT_AND",
    "BIT_OR",
    "BIT_XOR",
    "PERCENTILE_CONT",
    "PERCENTILE_DISC",
    "ROW_NUMBER",
    "RANK",
    "DENSE_RANK",
    "NTILE",
    "LAG",
    "LEAD",
    "FIRST_VALUE",
    "LAST_VALUE",
    "NTH_VALUE",
    "CUME_DIST",
    "PERCENT_RANK",
    // String functions.
    "LOWER",
    "UPPER",
    "TRIM",
    "LTRIM",
    "RTRIM",
    "SUBSTRING",
    "SUBSTR",
    "LEFT",
    "RIGHT",
    "LEN",
    "LENGTH",
    "CHAR_LENGTH",
    "CHARACTER_LENGTH",
    "OCTET_LENGTH",
    "BIT_LENGTH",
    "REPLACE",
    "CONCAT",
    "CONCAT_WS",
    "SPLIT_PART",
    "STRING_SPLIT",
    "POSITION",
    "STRPOS",
    "OVERLAY",
    "ASCII",
    "CHR",
    "CHAR",
    "NCHAR",
    "UNICODE",
    "INITCAP",
    "REVERSE",
    "REPLICATE",
    "STUFF",
    "TRANSLATE",
    "SPACE",
    "STR",
    "QUOTENAME",
    "CHARINDEX",
    "PATINDEX",
    "SOUNDEX",
    "DIFFERENCE",
    "MD5",
    "SHA1",
    "SHA2",
    "HASHBYTES",
    "ENCODE",
    "DECODE",
    // Date/time functions.
    "DATE_TRUNC",
    "DATE_PART",
    "DATEADD",
    "DATEDIFF",
    "DATEDIFF_BIG",
    "DATENAME",
    "DATEPART",
    "DATEFROMPARTS",
    "DATETIMEFROMPARTS",
    "DATETIME2FROMPARTS",
    "SMALLDATETIMEFROMPARTS",
    "TIMEFROMPARTS",
    "EOMONTH",
    "EXTRACT",
    "NOW",
    "GETDATE",
    "GETUTCDATE",
    "SYSDATETIME",
    "SYSUTCDATETIME",
    "SYSDATETIMEOFFSET",
    "CURRENT_TIMESTAMP",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "TO_CHAR",
    "TO_DATE",
    "TO_TIMESTAMP",
    "TO_NUMBER",
    "AGE",
    "MAKE_DATE",
    "MAKE_TIME",
    "MAKE_TIMESTAMP",
    "MAKE_TIMESTAMPTZ",
    "MAKE_INTERVAL",
    "DATE_BIN",
    "JUSTIFY_DAYS",
    "JUSTIFY_HOURS",
    "JUSTIFY_INTERVAL",
    "ISFINITE",
    "CLOCK_TIMESTAMP",
    "STATEMENT_TIMESTAMP",
    "TRANSACTION_TIMESTAMP",
    "TIMEOFDAY",
    // Math functions.
    "ABS",
    "ROUND",
    "CEIL",
    "CEILING",
    "FLOOR",
    "TRUNC",
    "POWER",
    "POW",
    "SQRT",
    "EXP",
    "LN",
    "LOG",
    "LOG10",
    "LOG2",
    "SIGN",
    "MOD",
    "GREATEST",
    "LEAST",
    "RANDOM",
    "RAND",
    "PI",
    "DEGREES",
    "RADIANS",
    "SIN",
    "COS",
    "TAN",
    "ASIN",
    "ACOS",
    "ATAN",
    "ATAN2",
    "COT",
    "SQUARE",
    "WIDTH_BUCKET",
    // Null handling, casts and conditionals.
    "COALESCE",
    "NULLIF",
    "ISNULL",
    "NVL",
    "NVL2",
    "IFNULL",
    "CAST",
    "CONVERT",
    "TRY_CAST",
    "TRY_CONVERT",
    "IIF",
    "IF",
    "CHOOSE",
    "FORMAT",
    "PARSE",
    "TRY_PARSE",
    // JSON functions.
    "JSON_EXTRACT",
    "JSONB_EXTRACT_PATH",
    "JSONB_EXTRACT_PATH_TEXT",
    "JSON_EXTRACT_PATH",
    "JSON_EXTRACT_PATH_TEXT",
    "JSON_VALUE",
    "JSON_QUERY",
    "JSON_MODIFY",
    "JSON_OBJECT",
    "JSON_ARRAY",
    "JSON_BUILD_OBJECT",
    "JSONB_BUILD_OBJECT",
    "JSON_BUILD_ARRAY",
    "JSONB_BUILD_ARRAY",
    "JSON_TYPEOF",
    "JSONB_TYPEOF",
    "JSON_ARRAY_LENGTH",
    "JSONB_ARRAY_LENGTH",
    "JSON_EACH",
    "JSONB_EACH",
    "JSON_EACH_TEXT",
    "JSONB_EACH_TEXT",
    "JSON_OBJECT_KEYS",
    "JSONB_OBJECT_KEYS",
    "TO_JSON",
    "TO_JSONB",
    "JSONB_PRETTY",
    "JSON_VALID",
    "ISJSON",
    "OPENJSON",
    // Array and series helpers.
    "ARRAY_LENGTH",
    "CARDINALITY",
    "ARRAY_TO_STRING",
    "STRING_TO_ARRAY",
    "ARRAY_POSITION",
    "ARRAY_APPEND",
    "ARRAY_PREPEND",
    "ARRAY_CAT",
    "ARRAY_REMOVE",
    "UNNEST",
    "GENERATE_SERIES",
    "GENERATE_SUBSCRIPTS",
    // Safe metadata/session helpers.
    "PG_BACKEND_PID",
    "CURRENT_DATABASE",
    "CURRENT_SCHEMA",
    "CURRENT_SCHEMAS",
    "CURRENT_USER",
    "SESSION_USER",
    "USER",
    "VERSION",
    "DB_NAME",
    "OBJECT_NAME",
    "OBJECT_ID",
    "SCHEMA_NAME",
    "SUSER_SNAME",
    "USER_NAME",
    "SYSTEM_USER",
    "PG_TOTAL_RELATION_SIZE",
    "PG_RELATION_SIZE",
    "PG_TABLE_SIZE",
    "PG_DATABASE_SIZE",
    "PG_SIZE_PRETTY",
    "NEWID",
    "GEN_RANDOM_UUID",
];

/// Read-only built-ins that only exist in ClickHouse.
///
/// Functions with external side effects (`file`, `url`, `remote`, `jdbc`, `sleep`) are left out
/// on purpose.
const CLICKHOUSE_ALLOWED_FUNCTIONS: &[&str] = &[
    "TOSTRING",
    "TOINT8",
    "TOINT16",
    "TOINT32",
    "TOINT64",
    "TOINT128",
    "TOUINT8",
    "TOUINT16",
    "TOUINT32",
    "TOUINT64",
    "TOFLOAT32",
    "TOFLOAT64",
    "TODECIMAL",
    "TOUUID",
    "TODATE",
    "TODATETIME",
    "TODATETIME64",
    "TOYYYYMM",
    "TOYYYYMMDD",
    "TOSTARTOFDAY",
    "TOSTARTOFHOUR",
    "TOSTARTOFWEEK",
    "TOSTARTOFMONTH",
    "TOSTARTOFQUARTER",
    "TOSTARTOFYEAR",
    "TOSTARTOFINTERVAL",
    "TOTIMEZONE",
    "TOTYPENAME",
    "FORMATDATETIME",
    "PARSEDATETIMEBESTEFFORT",
    "DATEDIFF",
    "DATESUB",
    "DATEADD",
    "TUNIXTIMESTAMP",
    "FROMUNIXTIMESTAMP",
    "UNIX_TIMESTAMP",
    "GROUPARRAY",
    "UNIQ",
    "UNIQEXACT",
    "UNIQCOMBINED",
    "ARGMAX",
    "ARGMIN",
    "ANY",
    "ANYLAST",
    "MEDIAN",
    "QUANTILE",
    "COUNTIF",
    "SUMIF",
    "AVGIF",
    "MINIF",
    "MAXIF",
    "MULTIIF",
    "ARRAYJOIN",
    "ARRAYMAP",
    "ARRAYFILTER",
    "SPLITBYCHAR",
    "SPLITBYSTRING",
    "HAS",
    "EMPTY",
    "NOTEMPTY",
    "POSITIONCASEINSENSITIVE",
    "MATCH",
    "ACCURATECAST",
    "STARTSWITH",
    "ENDSWITH",
    "VERSION",
    "CURRENTDATABASE",
    "HOSTNAME",
    "JSONEXTRACTSTRING",
    "JSONEXTRACTINT",
    "FORMATREADABLESIZE",
];

/// Read-only built-ins that only exist in MySQL and MariaDB.
///
/// `SLEEP`, `BENCHMARK`, `GET_LOCK`, `LOAD_FILE` and similar functions are left out on purpose.
const MYSQL_ALLOWED_FUNCTIONS: &[&str] = &[
    "GROUP_CONCAT",
    "ANY_VALUE",
    "LCASE",
    "UCASE",
    "MID",
    "LPAD",
    "RPAD",
    "INSTR",
    "LOCATE",
    "SUBSTRING_INDEX",
    "FIND_IN_SET",
    "FIELD",
    "ELT",
    "HEX",
    "UNHEX",
    "BIN_TO_UUID",
    "UUID_TO_BIN",
    "REGEXP_LIKE",
    "REGEXP_REPLACE",
    "REGEXP_SUBSTR",
    "REGEXP_INSTR",
    "CURDATE",
    "CURTIME",
    "UTC_DATE",
    "UTC_TIME",
    "UTC_TIMESTAMP",
    "SYSDATE",
    "DATE_ADD",
    "DATE_SUB",
    "ADDDATE",
    "SUBDATE",
    "TIMESTAMPADD",
    "TIMESTAMPDIFF",
    "TIMEDIFF",
    "DATE_FORMAT",
    "TIME_FORMAT",
    "STR_TO_DATE",
    "UNIX_TIMESTAMP",
    "FROM_UNIXTIME",
    "CONVERT_TZ",
    "YEAR",
    "QUARTER",
    "MONTH",
    "MONTHNAME",
    "WEEK",
    "WEEKDAY",
    "YEARWEEK",
    "DAY",
    "DAYNAME",
    "DAYOFMONTH",
    "DAYOFWEEK",
    "DAYOFYEAR",
    "LAST_DAY",
    "HOUR",
    "MINUTE",
    "SECOND",
    "MICROSECOND",
    "SEC_TO_TIME",
    "TIME_TO_SEC",
    "TO_DAYS",
    "TRUNCATE",
    "CRC32",
    "JSON_UNQUOTE",
    "JSON_CONTAINS",
    "JSON_CONTAINS_PATH",
    "JSON_KEYS",
    "JSON_LENGTH",
    "JSON_SEARCH",
    "JSON_TYPE",
    "DATABASE",
    "SCHEMA",
    "CONNECTION_ID",
];

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{
        AgentScope, AuthMethod, ConnectionProfile, Environment, ScopedConnection, SecretKey,
        ServiceKind,
    };
    use uuid::Uuid;

    fn scope_with(environment: Environment) -> AgentScope {
        let profile = ConnectionProfile::new(
            "prod-pg",
            ServiceKind::Postgres,
            environment,
            "db.internal",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        AgentScope {
            environment,
            active: Some(profile.id),
            connections: vec![ScopedConnection {
                alias: "c1".to_string(),
                profile,
                database: Some("app".to_string()),
            }],
        }
    }

    #[test]
    fn allows_safe_select_and_with_queries() {
        let safe = [
            "SELECT id, name FROM users WHERE id = 1",
            "SELECT COUNT(*) AS total, SUM(score), AVG(score), MIN(score), MAX(score) FROM players",
            "SELECT COALESCE(display_name, name) FROM players",
            "SELECT NULLIF(score, 0) FROM players",
            "SELECT LOWER(name), UPPER(name), TRIM(name), LENGTH(name) FROM players",
            "SELECT CONCAT(first_name, ' ', last_name), SUBSTRING(name, 1, 3) FROM players",
            "SELECT DATE_TRUNC('day', created_at), EXTRACT(YEAR FROM created_at), NOW() FROM events",
            "SELECT CAST(score AS numeric(10, 2)), ROUND(AVG(score), 2), ABS(-1) FROM players",
            "SELECT ROW_NUMBER() OVER (PARTITION BY team ORDER BY score DESC) AS rn FROM players",
            "SELECT RANK() OVER (ORDER BY score DESC), DENSE_RANK() OVER (ORDER BY score DESC) FROM players",
            "SELECT * FROM (SELECT 1 AS n) AS sub",
            "SELECT * FROM players WHERE id IN (1, 2, 3) AND EXISTS (SELECT 1 FROM teams)",
            "SELECT * FROM players WHERE score > 0 AND active = TRUE OR NOT archived",
            "WITH totals AS (SELECT team_id, COUNT(*) AS n FROM players GROUP BY team_id) SELECT * FROM totals",
            "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 5) SELECT n FROM t",
            "SELECT 'pg_terminate_backend(1)' AS literal FROM players",
            "SELECT 1 -- pg_terminate_backend(1)\n",
            "SELECT 1 /* dblink('x') */",
            "SELECT * FROM players WHERE name = 'it''s fine'",
            "SELECT pg_catalog.lower('ABC') AS lowered",
            "SELECT * FROM players ORDER BY score DESC NULLS LAST LIMIT 10",
            "WITH RECURSIVE tree(id) AS (SELECT id FROM nodes) SELECT id FROM tree",
            "SELECT team, STRING_AGG(name, ', ' ORDER BY name) FROM players GROUP BY team",
            "SELECT COUNT(*) OVER () FROM players",
            "SELECT x::numeric(10,2) FROM t",
            "SELECT CONVERT(varchar(10), created_at, 120) FROM t",
        ];
        for sql in safe {
            validate_probe_sql(sql, Dialect::Postgres)
                .unwrap_or_else(|err| panic!("expected `{sql}` to be allowed, got {err}"));
        }
        validate_probe_sql("SELECT TOP (10) [name] FROM [dbo].[players]", Dialect::TSql).unwrap();
    }

    #[test]
    fn rejects_dangerous_functions_including_quoted_and_qualified() {
        for sql in [
            "SELECT pg_terminate_backend(123)",
            "SELECT \"pg_terminate_backend\"(123)",
            "SELECT pg_catalog.pg_terminate_backend(123)",
            "SELECT dblink('host=x', 'SELECT 1')",
            "SELECT * FROM pg_catalog.pg_sleep(10)",
            "SELECT set_config('search_path', 'public', false)",
            "SELECT nextval('seq')",
            "SELECT lo_import('/etc/passwd')",
        ] {
            let err = validate_probe_sql(sql, Dialect::Postgres).expect_err(sql);
            assert!(
                err.contains("not allowed"),
                "unexpected error for `{sql}`: {err}"
            );
        }
        let err = validate_probe_sql("SELECT pg_terminate_backend(123)", Dialect::Postgres)
            .expect_err("must reject");
        assert!(err.contains("pg_terminate_backend"), "{err}");

        let err = validate_probe_sql("SELECT [pg_terminate_backend](123)", Dialect::TSql)
            .expect_err("must reject bracket quoted function");
        assert!(err.contains("pg_terminate_backend"), "{err}");

        let err = validate_probe_sql("SELECT \"pg_terminate_backend\"(123)", Dialect::Postgres)
            .expect_err("must reject quoted function");
        assert!(err.contains("pg_terminate_backend"), "{err}");

        let err = validate_probe_sql(
            "SELECT pg_catalog.pg_terminate_backend(123)",
            Dialect::Postgres,
        )
        .expect_err("must reject qualified function");
        assert!(
            err.contains("pg_catalog.pg_terminate_backend"),
            "qualified name must be reported: {err}"
        );
    }

    #[test]
    fn rejects_postgres_array_subscripts_with_dangerous_functions() {
        for sql in [
            "SELECT ARRAY[pg_terminate_backend(123)]",
            "SELECT ARRAY[pg_read_file('/etc/passwd')]",
            "SELECT (ARRAY[1,2])[pg_sleep(100)::int]",
        ] {
            let err = validate_probe_sql(sql, Dialect::Postgres).expect_err(sql);
            assert!(
                err.contains("not allowed"),
                "unexpected error for `{sql}`: {err}"
            );
        }
    }

    #[test]
    fn rejects_three_and_four_part_object_names() {
        for sql in [
            "SELECT * FROM other_db.public.players",
            "SELECT * FROM server.other_db.public.players",
            "SELECT other_db..players.id FROM players",
        ] {
            let err = validate_probe_sql(sql, Dialect::Postgres).expect_err(sql);
            assert!(
                err.contains("more than two parts"),
                "unexpected error for `{sql}`: {err}"
            );
        }
        assert!(validate_probe_sql("SELECT * FROM public.players", Dialect::Postgres).is_ok());
        assert!(validate_probe_sql("SELECT DB_NAME()", Dialect::TSql).is_ok());
    }

    #[test]
    fn rejects_multiple_statements_and_non_select_probes() {
        for sql in [
            "SELECT 1; DROP TABLE x",
            "SELECT 1; DELETE FROM x",
            "SELECT 1;\nSELECT 2",
            "UPDATE users SET name = 'x'",
            "DELETE FROM users",
            "INSERT INTO users VALUES (1)",
            "EXPLAIN SELECT 1",
            "SET search_path = public",
            "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x",
        ] {
            assert!(
                validate_probe_sql(sql, Dialect::Postgres).is_err(),
                "expected `{sql}` to be rejected"
            );
        }
        assert!(validate_probe_sql("SELECT 1; DROP TABLE x", Dialect::TSql).is_err());
        assert!(validate_probe_sql("SELECT 1\nGO\nSELECT 2", Dialect::TSql).is_err());
        assert!(validate_probe_sql("", Dialect::Postgres).is_err());
    }

    #[test]
    fn allows_leading_comments_and_trailing_semicolon() {
        validate_probe_sql(
            "-- inspect\n/* another */ SELECT id FROM players;",
            Dialect::Postgres,
        )
        .unwrap();
    }

    #[test]
    fn mysql_probes_follow_mysql_rules() {
        let check = |sql: &str| validate_probe_sql(sql, Dialect::MySql);
        for sql in [
            "SELECT o.id, `o`.`total` FROM `order lines` AS o JOIN users u ON u.id = o.user_id",
            "SELECT GROUP_CONCAT(name), DATE_FORMAT(created_at, '%Y') FROM users GROUP BY id",
            "SELECT EXTRACT(YEAR FROM u.created_at) FROM users u WHERE u.name = \"it's\"",
            "SELECT * FROM a, (SELECT b.id FROM b) c WHERE a.id IN (a.x, c.id) ORDER BY a.id, c.id",
            "SELECT TABLE_NAME FROM information_schema.tables WHERE table_schema = DATABASE()",
            "SELECT 1 # SLEEP(1)",
            "SELECT t1.e, 1.5, 2e3, 1.0FROM t1 WHERE t1.5x > @min AND t1.limit = 1",
            "SELECT * FROM 1table JOIN b USE INDEX FOR JOIN (i) ON b.id = 1.5",
        ] {
            check(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
        for sql in [
            "SELECT SLEEP(1)",
            "SELECT `SLEEP`(1)",
            "SELECT BENCHMARK(1000000, MD5('x'))",
            "SELECT GET_LOCK('x', 1)",
            "SELECT LOAD_FILE('/etc/passwd')",
            "SELECT 1 /*! , SLEEP(1) */",
            "SELECT '\\'' , SLEEP(1) -- '",
            "SELECT 1; SELECT 2",
            "SHOW TABLES",
            "SELECT * FROM users INTO OUTFILE '/tmp/x'",
            // Two-part table names leave the active database.
            "SELECT * FROM other.users",
            "SELECT * FROM `other` . `users` AS other",
            "SELECT * FROM a JOIN other.users u ON u.id = a.id",
            "SELECT * FROM a JOIN b ON a.id = b.id, other.users",
            "SELECT * FROM (a, other.users)",
            "SELECT * FROM a WHERE id IN (SELECT id FROM other.users)",
            "SELECT 1 UNION TABLE other.users",
            "SELECT * FROM 1db.users",
            "SELECT * FROM db€.users",
            "SELECT * FROM { OJ other.users u LEFT JOIN a ON a.id = u.id }",
            // A number ends where the server ends it, not at the next space.
            "SELECT name, 1.0FROM other.users",
            "SELECT 1.0FROM mysql.user",
            "SELECT .5FROM other.users",
            "SELECT 1e1FROM other.users",
            "SELECT 1e+1FROM other.users",
            "SELECT \\NFROM other.users",
            "SELECT * FROM a WHERE id = 1.0UNION SELECT * FROM other.users",
            "SELECT * FROM other.5users",
            "SELECT * FROM other 1.e.users",
            "SELECT SLEEP 1.e(5)",
            // `#` starts a comment, so the `/*` after it does not.
            "SELECT id#/*\nFROM other.users #*/",
            "SELECT @a#/*\nFROM other.users #*/",
            // Clause keywords that do not end the table list.
            "SELECT * FROM a JOIN b ON a.id = b.limit, other.users",
            "SELECT * FROM a JOIN b ON a.id = @limit, other.users",
            "SELECT * FROM a USE INDEX FOR ORDER BY (i), other.users",
        ] {
            assert!(check(sql).is_err(), "{sql}");
        }
        // MySQL-only names stay unknown to the other dialects.
        assert!(validate_probe_sql("SELECT GROUP_CONCAT(name) FROM t", Dialect::Postgres).is_err());

        validate_single_statement("SELECT 'a\\'; b' # ; c", Dialect::MySql).unwrap();
        assert!(
            validate_single_statement("SELECT 1 /*! ; DROP TABLE t */", Dialect::MySql).is_err()
        );
        assert!(is_permission_denied_error(
            "SELECT command denied to user 'app'@'%' for table 'users'"
        ));
    }

    #[test]
    fn clickhouse_probes_follow_clickhouse_rules() {
        let check = |sql: &str| validate_probe_sql(sql, Dialect::ClickHouse);
        for sql in [
            "SELECT id, `name` FROM events WHERE id = 1",
            "SELECT count(), uniq(user_id), toStartOfHour(ts) FROM events GROUP BY toStartOfHour(ts)",
            "SELECT * FROM system.tables WHERE database = currentDatabase()",
            "SELECT * FROM system.columns WHERE database = currentDatabase()",
            "SELECT * FROM system.parts LIMIT 10",
            "SELECT * FROM system.settings",
            "SELECT * FROM \"events\" LIMIT 10",
            "SELECT * FROM events WHERE id IN (events.id, 2)",
            "SELECT EXTRACT(YEAR FROM events.created_at) FROM events",
            "SELECT e.id FROM events AS e",
            "SELECT t.name FROM system.tables AS t",
            "SELECT 1 # SLEEP(3)",
            "SELECT 1 -- comment\n",
            "SELECT 'a\\'b' AS s",
            "SELECT $$'DROP TABLE x'$$ AS s",
            "SELECT $tag$sleep(3)$tag$ AS s",
            "SELECT $1$abc$1$ AS s",
            "SELECT $123$abc$123$ AS s",
            "SELECT 1 // SLEEP(3)",
            "WITH totals AS (SELECT team_id, count() AS n FROM events GROUP BY team_id) SELECT * FROM totals",
        ] {
            check(sql).unwrap_or_else(|err| panic!("expected `{sql}` to be allowed, got {err}"));
        }
        for sql in [
            "SELECT * FROM other.events",
            "SELECT * FROM `other` . `events`",
            "SELECT * FROM events WHERE id IN other.events",
            "SELECT * FROM events WHERE id IN (secret_db.users)",
            "SELECT 1 IN (secret_db.t)",
            "SELECT * FROM events WHERE id IN (secret_db.t)",
            "SELECT * FROM t AS limit, secret_db.users",
            "SELECT substring((FROM secret_db.t SELECT max(x)), 1, 50)",
            "SELECT count() FROM t WHERE in(id, secret_db.users)",
            "SELECT foo.id FROM events",
            "SELECT 1 AS secret_db, secret_db.users FROM events",
            "SELECT $a-b$'sleep(3)'$a-b$ AS s",
            "SELECT $\n$'sleep(3)'$\n$ AS s",
            "WITH 1 AS y FROM other.events SELECT y",
            "SELECT (FROM other.events SELECT max(id))",
            "SELECT * FROM system.query_log",
            "SELECT * FROM system.processes",
            "SELECT url\u{200B}('http://example.com')",
            "SELECT * FROM secret_db\u{200B}.events",
            "SELECT * FROM secret_db\u{FEFF}.events",
            "SELECT 1; SELECT 2",
            "SELECT * FROM events INTO OUTFILE '/tmp/x'",
            "SELECT sleep(3)",
            "SELECT * FROM db.tbl.extra",
            "SELECT 1 /* outer /* inner */ */",
            "UPDATE events SET value = 1",
            "SELECT file('/etc/passwd')",
            "SELECT $$'$$, sleep(3) --'",
            "SELECT $$'$$ AS x FROM secret_db.t --'",
            "SELECT $tag$'$tag$ AS x FROM secret_db.t --'",
            "SELECT $1$'$1$ INTO OUTFILE '/tmp/x' --'",
            "SELECT $1$'$1$; DROP TABLE t --'",
            "SELECT $1$'$1$ AS x FROM secret_db.t --'",
            "SELECT $1$'$1$, sleep(3) --'",
            "SELECT $a-b$'$a-b$ AS x FROM secret_db.t --'",
            "SELECT $a-b$'$a-b$, sleep(3) --'",
            "SELECT $1$unterminated",
            "SELECT $$unterminated",
            "SELECT ‘x’ INTO OUTFILE '/tmp/x'",
            "SELECT “x” INTO OUTFILE '/tmp/x'",
            "SELECT 1 // comment\n; SELECT 2",
            "SELECT * FROM events WHERE x = 'unterminated",
        ] {
            assert!(check(sql).is_err(), "expected `{sql}` to be rejected");
        }
        validate_single_statement("SELECT 'a\\'; b' # ; c", Dialect::ClickHouse).unwrap();
    }

    #[test]
    fn validates_single_statement_for_proposals() {
        validate_single_statement("SELECT 1", Dialect::Postgres).unwrap();
        validate_single_statement("UPDATE t SET x = 1 WHERE id = 1;", Dialect::TSql).unwrap();
        assert!(validate_single_statement("SELECT 1; SELECT 2", Dialect::Postgres).is_err());
        assert!(validate_single_statement("   ", Dialect::Postgres).is_err());
    }

    #[test]
    fn resolves_aliases_only_within_scope() {
        let scope = scope_with(Environment::Prod);
        let resolved = resolve_connection(&scope, "c1").unwrap();
        assert_eq!(resolved.alias, "c1");
        assert_eq!(resolved.profile.environment, Environment::Prod);

        let err = resolve_connection(&scope, "c2").unwrap_err();
        assert!(err.contains("unknown connection alias"), "{err}");
        assert!(resolve_connection(&scope, "").is_err());

        let mut other_env = scope.clone();
        other_env.connections[0].profile.environment = Environment::Dev;
        let err = resolve_connection(&other_env, "c1").unwrap_err();
        assert!(err.contains("outside the active"), "{err}");
    }

    #[test]
    fn row_value_policy_and_permission_classification() {
        let policy = AgentPolicy {
            never_send_row_values: true,
            approved_prod_probes: false,
            approved_prod_logs: false,
            approved_prod_data: false,
        };
        let err = ensure_row_values_allowed(&policy, "sql_probe").unwrap_err();
        assert!(err.contains("never send row values"), "{err}");
        assert!(ensure_row_values_allowed(&AgentPolicy::default(), "sql_probe").is_err());
        let opted_in = AgentPolicy {
            never_send_row_values: false,
            ..AgentPolicy::default()
        };
        assert!(ensure_row_values_allowed(&opted_in, "sql_probe").is_ok());

        assert!(requires_prod_approval(Environment::Prod));
        assert!(!requires_prod_approval(Environment::Test));
        assert!(!requires_prod_approval(Environment::Dev));

        assert!(is_permission_denied_error(
            "SQL Server denied access to the execution plan: SHOWPLAN permission is required"
        ));
        assert!(is_permission_denied_error(
            "permission denied for table users"
        ));
        assert!(!is_permission_denied_error(
            "column \"scroe\" does not exist"
        ));
    }
}
