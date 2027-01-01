//! Best-effort SQL read-only guard.
//!
//! This is a defense-in-depth check for the UI layer, not a SQL parser. It strips comments and
//! string literals, splits the input into statements, verifies that every statement starts with a
//! read-only keyword and that no write/DDL/transaction keyword appears as a standalone token.
//!
//! Four dialects are supported: PostgreSQL, T-SQL, MySQL and ClickHouse. The T-SQL path
//! additionally splits scripts on `GO` batch separators and restricts `SET` to session options
//! that cannot weaken read-only execution. The MySQL and ClickHouse paths follow the lexical rules
//! in [`crate::mysql_lex`] and [`crate::clickhouse_lex`].
//!
//! Providers must still enforce read-only mode at the protocol level (for example by opening
//! read-only transactions), because every string based guard can be bypassed by creative SQL.

use serde::{Deserialize, Serialize};

use crate::clickhouse_lex::{ClickHouseSpanKind, scan_clickhouse_span};
use crate::error::{CoreError, CoreResult};
use crate::mysql_lex::{MySqlSpanKind, MySqlWordKind, scan_mysql_span, scan_mysql_word};
use crate::plan::ExplainMode;
use crate::provider::QueryRequest;

/// SQL dialect whose read-only rules the guard applies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dialect {
    /// PostgreSQL.
    #[default]
    Postgres,
    /// Microsoft SQL Server (T-SQL).
    TSql,
    /// MySQL and MariaDB.
    #[serde(rename = "mysql")]
    MySql,
    /// ClickHouse.
    #[serde(rename = "clickhouse")]
    ClickHouse,
}

/// Keywords that may start a read-only PostgreSQL statement.
///
/// `SET` is intentionally absent: `SET default_transaction_read_only = off`, `SET ROLE` and
/// `SET SESSION AUTHORIZATION` all change session state and can weaken the read-only guarantee.
const POSTGRES_ALLOWED_PREFIXES: &[&str] = &[
    "SELECT", "WITH", "SHOW", "EXPLAIN", "VALUES", "TABLE", "DESCRIBE", "DESC",
];

/// Keywords that may start a read-only T-SQL statement.
///
/// `SET` is accepted only for the session options listed in [`TSQL_SAFE_SET_OPTIONS`].
const TSQL_ALLOWED_PREFIXES: &[&str] = &["SELECT", "WITH", "DECLARE", "SET", "PRINT"];

/// Keywords that may start a read-only MySQL statement.
const MYSQL_ALLOWED_PREFIXES: &[&str] = &[
    "SELECT", "WITH", "SHOW", "EXPLAIN", "DESCRIBE", "DESC", "VALUES", "TABLE",
];

/// Keywords that may start a read-only ClickHouse statement.
const CLICKHOUSE_ALLOWED_PREFIXES: &[&str] = &[
    "SELECT", "WITH", "SHOW", "EXPLAIN", "DESCRIBE", "DESC", "VALUES", "TABLE",
];

/// Keywords that must never appear as standalone tokens in a read-only ClickHouse statement.
///
/// `INTO` rejects `SELECT ... INTO OUTFILE`. `SYSTEM` is intentionally absent because `system.*`
/// is a normal read-only table qualifier; the prefix allowlist already rejects top-level `SYSTEM`
/// administration statements.
const CLICKHOUSE_FORBIDDEN_KEYWORDS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "MERGE", "CREATE", "ALTER", "DROP", "OPTIMIZE", "KILL", "GRANT",
    "REVOKE", "SET", "RESET", "USE", "ATTACH", "DETACH", "RENAME", "EXCHANGE", "MOVE", "BACKUP",
    "RESTORE", "BEGIN", "COMMIT", "ROLLBACK", "CALL", "WATCH", "INTO", "OUTFILE",
];

/// ClickHouse table functions that read external files, URLs or other services.
const CLICKHOUSE_EXTERNAL_TABLE_FUNCTIONS: &[&str] = &[
    "URL",
    "URLCLUSTER",
    "REMOTE",
    "REMOTESECURE",
    "FILE",
    "S3",
    "S3CLUSTER",
    "GCS",
    "AZUREBLOBSTORAGE",
    "AZUREBLOBSTORAGECLUSTER",
    "HDFS",
    "HDFSCLUSTER",
    "JDBC",
    "ODBC",
    "MYSQL",
    "POSTGRESQL",
    "MONGODB",
    "REDIS",
    "SQLITE",
    "ICEBERG",
    "ICEBERGCLUSTER",
    "DELTALAKE",
    "DELTALAKECLUSTER",
    "HUDI",
    "HUDICLUSTER",
    "CLUSTER",
    "CLUSTERALLREPLICAS",
    "EXECUTABLE",
    "INPUT",
];

/// Keywords that must never appear as standalone tokens in a read-only MySQL statement.
///
/// MySQL needs a `;` between statements, so every statement is also checked for its first keyword.
/// That is why `REPLACE` and `TRUNCATE` are absent: past the first token they can only be the
/// built-in functions of the same name. `INTO` rejects `SELECT ... INTO OUTFILE`, `LOCK` rejects
/// `LOCK IN SHARE MODE`, and `NEXTVAL`/`SETVAL` advance MariaDB sequences. `GET_LOCK` takes a lock
/// other sessions wait for, and `LOAD_FILE` reads files of the server.
const MYSQL_FORBIDDEN_KEYWORDS: &[&str] = &[
    "INSERT",
    "UPDATE",
    "DELETE",
    "DROP",
    "ALTER",
    "CREATE",
    "GRANT",
    "REVOKE",
    "CALL",
    "EXECUTE",
    "INTO",
    "LOCK",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
    "NEXTVAL",
    "SETVAL",
    "GET_LOCK",
    "LOAD_FILE",
];

/// Keywords that must never appear as standalone tokens in a read-only PostgreSQL statement.
const POSTGRES_FORBIDDEN_KEYWORDS: &[&str] = &[
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "DROP",
    "ALTER",
    "CREATE",
    "TRUNCATE",
    "GRANT",
    "REVOKE",
    "EXEC",
    "EXECUTE",
    "CALL",
    "COPY",
    "INTO",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
    "VACUUM",
    "REINDEX",
    "LOCK",
    "UPSERT",
    "ATTACH",
    "DETACH",
    "PRAGMA",
];

/// Keywords that must never appear as standalone tokens in a read-only T-SQL statement.
///
/// `INTO` rejects `SELECT ... INTO`, which materializes a new table. The procedural entries block
/// access paths that leave the current database (`EXEC`, `OPENQUERY`, `OPENROWSET`,
/// `OPENDATASOURCE`), server administration (`DBCC`, `BACKUP`, `RESTORE`) and explicit
/// transaction control. `sp_*`/`xp_*` procedures are rejected separately by prefix.
const TSQL_FORBIDDEN_KEYWORDS: &[&str] = &[
    "INTO",
    "EXEC",
    "EXECUTE",
    "MERGE",
    "OPENQUERY",
    "OPENROWSET",
    "OPENDATASOURCE",
    "BULK",
    "DBCC",
    "BACKUP",
    "RESTORE",
    "USE",
    "INSERT",
    "UPDATE",
    "DELETE",
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "GRANT",
    "REVOKE",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
    "CALL",
    "COPY",
    "UPSERT",
    "ATTACH",
    "DETACH",
    "PRAGMA",
    "VACUUM",
    "REINDEX",
    "LOCK",
    "KILL",
    "SHUTDOWN",
    "RECONFIGURE",
    "WAITFOR",
    "DENY",
    "WRITETEXT",
    "UPDATETEXT",
    "ENABLE",
    "DISABLE",
    "SETUSER",
    "REVERT",
    "CHECKPOINT",
    // Blocks `NEXT VALUE FOR`, which advances a sequence.
    "NEXT",
];

/// T-SQL `SET` options that only affect parsing, formatting or diagnostics for the session.
const TSQL_SAFE_SET_OPTIONS: &[&str] = &[
    "NOCOUNT",
    "LANGUAGE",
    "DATEFORMAT",
    "QUOTED_IDENTIFIER",
    "ARITHABORT",
];

/// Prefixes for the `SET ANSI_*` family of session options.
const TSQL_SAFE_SET_PREFIXES: &[&str] = &["ANSI_"];

/// Statement prefixes allowed in writable T-SQL actual execution-plan mode.
const TSQL_EXPLAIN_ALLOWED_PREFIXES: &[&str] = &[
    "SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "MERGE", "DECLARE", "SET",
];

/// Keywords rejected in writable T-SQL actual execution-plan mode.
const TSQL_EXPLAIN_FORBIDDEN_KEYWORDS: &[&str] = &[
    "COMMIT",
    "ROLLBACK",
    "SAVE",
    "SAVEPOINT",
    "BEGIN",
    "EXEC",
    "EXECUTE",
    "OPENQUERY",
    "OPENROWSET",
    "OPENDATASOURCE",
    "XACT_ABORT",
    "IMPLICIT_TRANSACTIONS",
    "SHUTDOWN",
    "KILL",
    "BACKUP",
    "RESTORE",
    "RECONFIGURE",
    "DBCC",
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "GRANT",
    "REVOKE",
    "USE",
    "BULK",
    "WAITFOR",
    "DENY",
    "CHECKPOINT",
    "WRITETEXT",
    "UPDATETEXT",
    "SETUSER",
    "REVERT",
];

/// Tokens that control SQL Server plan collection itself.
const TSQL_SHOWPLAN_TOKENS: &[&str] = &[
    "SHOWPLAN_ALL",
    "SHOWPLAN_TEXT",
    "SHOWPLAN_XML",
    "STATISTICS",
];

/// Resolves the effective read-only mode for `request` and rejects write statements when it is
/// active, applying the PostgreSQL rules.
///
/// Providers call this before any network I/O so a read-only violation never reaches the server.
/// Returns the effective read-only flag so callers can select the matching execution path.
pub fn enforce(request: &QueryRequest, provider_read_only: bool) -> CoreResult<bool> {
    enforce_dialect(request, provider_read_only, Dialect::Postgres)
}

/// Resolves the effective read-only mode for `request` and rejects write statements when it is
/// active, applying the rules of `dialect`.
pub fn enforce_dialect(
    request: &QueryRequest,
    session_read_only: bool,
    dialect: Dialect,
) -> CoreResult<bool> {
    let read_only = request.effective_read_only(session_read_only);
    if read_only {
        ensure_read_only_dialect(&request.sql, dialect)?;
    }
    Ok(read_only)
}

/// Ensures `sql` only contains read-only PostgreSQL statements.
///
/// Empty, whitespace-only and comment-only input is accepted.
pub fn ensure_read_only(sql: &str) -> CoreResult<()> {
    ensure_read_only_dialect(sql, Dialect::Postgres)
}

/// Whether `sql` contains only read-only statements for `dialect`.
///
/// Empty, whitespace-only and comment-only input is accepted as read-only.
pub fn is_read_only_dialect(sql: &str, dialect: Dialect) -> bool {
    ensure_read_only_dialect(sql, dialect).is_ok()
}

/// Ensures `sql` only contains read-only statements for `dialect`.
///
/// Empty, whitespace-only and comment-only input is accepted. In T-SQL the script is first split
/// into `GO` batches so each batch is validated on its own.
pub fn ensure_read_only_dialect(sql: &str, dialect: Dialect) -> CoreResult<()> {
    let cleaned = strip_literals_and_comments(sql, dialect, true)?;
    match dialect {
        Dialect::Postgres | Dialect::MySql | Dialect::ClickHouse => check_script(&cleaned, dialect),
        Dialect::TSql => split_batches(&cleaned)
            .into_iter()
            .try_for_each(|batch| check_script(batch, dialect)),
    }
}

/// Validates that `sql` can be wrapped in an execution-plan request for `dialect`.
///
/// The provider adds the server-specific explain syntax, so the SQL must not already contain a
/// leading `EXPLAIN` (PostgreSQL) or session-level `SHOWPLAN` / `STATISTICS` options (T-SQL).
/// Actual execution plans on read-only connections must satisfy the read-only guard; writable
/// T-SQL actual plans also reject batch separators and statements that can escape the intended
/// single-statement execution context.
pub fn ensure_explainable(
    sql: &str,
    mode: ExplainMode,
    read_only: bool,
    dialect: Dialect,
) -> CoreResult<()> {
    if sql.trim().is_empty() {
        return Err(CoreError::Query("SQL is empty".into()));
    }

    if first_keyword_ignoring_comments(sql).as_deref() == Some("EXPLAIN") {
        return Err(CoreError::Query(
            "Remove the leading EXPLAIN keyword; Kestrel adds it automatically.".into(),
        ));
    }

    if mode == ExplainMode::Actual && read_only {
        ensure_read_only_dialect(sql, dialect)?;
    }

    match dialect {
        Dialect::Postgres | Dialect::MySql | Dialect::ClickHouse => Ok(()),
        Dialect::TSql => {
            if has_go_separator_line(sql) {
                return Err(CoreError::Query(
                    "T-SQL execution plans must be a single batch without GO batch separators"
                        .into(),
                ));
            }

            let strict_scan = mode == ExplainMode::Actual && read_only;
            let cleaned = strip_literals_and_comments(sql, Dialect::TSql, strict_scan)?;
            let tokens = tokenize(&cleaned);
            if tokens
                .iter()
                .any(|token| TSQL_SHOWPLAN_TOKENS.contains(&token.as_str()))
            {
                return Err(CoreError::Query(
                    "Remove SET SHOWPLAN_* and SET STATISTICS from the SQL; Kestrel manages \
                     showplan collection automatically"
                        .into(),
                ));
            }

            for statement in cleaned.split(';') {
                let statement_tokens = tokenize(statement);
                let Some(first) = statement_tokens.first() else {
                    continue;
                };
                if first == "__QIDENT__" {
                    return Err(CoreError::Query(
                        "Statements starting with a quoted identifier are not allowed in T-SQL \
                         execution plan mode"
                            .into(),
                    ));
                }
                if mode == ExplainMode::Actual && !read_only {
                    if !TSQL_EXPLAIN_ALLOWED_PREFIXES.contains(&first.as_str()) {
                        return Err(CoreError::Query(format!(
                            "Statement starting with `{first}` is not allowed in T-SQL actual \
                             execution plan mode"
                        )));
                    }
                    if statement_tokens.windows(3).any(|window| {
                        window[0] == "NEXT" && window[1] == "VALUE" && window[2] == "FOR"
                    }) {
                        return Err(CoreError::Query(
                            "Sequence `NEXT VALUE FOR` is not allowed in T-SQL actual execution \
                             plan mode"
                                .into(),
                        ));
                    }
                    if let Some(token) = statement_tokens.iter().find(|token| {
                        TSQL_EXPLAIN_FORBIDDEN_KEYWORDS.contains(&token.as_str())
                            || token.starts_with("SP_")
                            || token.starts_with("XP_")
                    }) {
                        return Err(CoreError::Query(format!(
                            "Keyword `{token}` is not allowed in T-SQL actual execution plan mode"
                        )));
                    }
                }
            }

            Ok(())
        }
    }
}

/// Returns the first SQL keyword ignoring leading whitespace and comments.
fn first_keyword_ignoring_comments(sql: &str) -> Option<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut index = 0usize;
    loop {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        if index + 1 < chars.len() && chars[index] == '-' && chars[index + 1] == '-' {
            index += 2;
            while index < chars.len() && chars[index] != '\n' && chars[index] != '\r' {
                index += 1;
            }
            continue;
        }
        if index + 1 < chars.len() && chars[index] == '/' && chars[index + 1] == '*' {
            index += 2;
            let mut depth = 1usize;
            while index < chars.len() && depth > 0 {
                if index + 1 < chars.len() && chars[index] == '/' && chars[index + 1] == '*' {
                    depth += 1;
                    index += 2;
                } else if index + 1 < chars.len() && chars[index] == '*' && chars[index + 1] == '/'
                {
                    depth -= 1;
                    index += 2;
                } else {
                    index += 1;
                }
            }
            continue;
        }
        break;
    }

    let start = index;
    while index < chars.len()
        && (chars[index].is_alphanumeric() || chars[index] == '_' || chars[index] == '$')
    {
        index += 1;
    }
    (index > start).then(|| {
        chars[start..index]
            .iter()
            .collect::<String>()
            .to_ascii_uppercase()
    })
}

/// Whether the script contains a standalone `GO` batch separator line outside literals/comments.
fn has_go_separator_line(sql: &str) -> bool {
    let mut state = ScanState::default();
    for segment in sql.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\n', '\r']);
        if is_go_line(&sanitize_line(line, &mut state)) {
            return true;
        }
    }
    false
}

/// Splits a T-SQL script on `GO` batch separators.
///
/// A separator is a line whose trimmed content is `GO` or `GO <count>`, case-insensitively. `GO`
/// inside single-quoted strings, double-quoted identifiers, `--` line comments and `/* ... */`
/// block comments (including nested ones) is ignored. Returned batches are trimmed and empty
/// batches are dropped.
pub fn split_batches(sql: &str) -> Vec<&str> {
    let mut batches = Vec::new();
    let mut state = ScanState::default();
    let mut batch_start = 0;
    let mut line_start = 0;

    for segment in sql.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\n', '\r']);
        if is_go_line(&sanitize_line(line, &mut state)) {
            push_batch(&mut batches, &sql[batch_start..line_start]);
            batch_start = line_start + segment.len();
        }
        line_start += segment.len();
    }

    push_batch(&mut batches, &sql[batch_start..]);
    batches
}

/// Validates every `;` separated statement in `cleaned`.
fn check_script(cleaned: &str, dialect: Dialect) -> CoreResult<()> {
    for statement in cleaned.split(';') {
        let tokens = tokenize(statement);
        let Some(first) = tokens.first() else {
            // Empty statement (for example a trailing or doubled semicolon).
            continue;
        };

        let allowed = match dialect {
            Dialect::Postgres => POSTGRES_ALLOWED_PREFIXES,
            Dialect::TSql => TSQL_ALLOWED_PREFIXES,
            Dialect::MySql => MYSQL_ALLOWED_PREFIXES,
            Dialect::ClickHouse => CLICKHOUSE_ALLOWED_PREFIXES,
        };
        if !allowed.contains(&first.as_str()) {
            return Err(CoreError::ReadOnlyViolation(
                "statement is not read-only".into(),
            ));
        }

        match dialect {
            Dialect::Postgres => check_postgres_statement(&tokens)?,
            Dialect::TSql => check_tsql_statement(&tokens)?,
            Dialect::MySql => check_mysql_statement(&tokens)?,
            Dialect::ClickHouse => check_clickhouse_statement(&tokens, statement)?,
        }
    }

    Ok(())
}

/// Applies the PostgreSQL-specific token rules.
fn check_postgres_statement(tokens: &[String]) -> CoreResult<()> {
    let Some(first) = tokens.first() else {
        return Ok(());
    };

    // EXPLAIN ANALYZE actually executes the statement, so it is never read-only safe. Some
    // clients/spellings use the British "ANALYSE".
    if first == "EXPLAIN"
        && tokens
            .iter()
            .any(|token| token == "ANALYZE" || token == "ANALYSE")
    {
        return Err(CoreError::ReadOnlyViolation(
            "statement is not read-only".into(),
        ));
    }

    // Row-locking clauses (`FOR UPDATE`, `FOR SHARE`, `FOR NO KEY UPDATE`, `FOR KEY SHARE`) take
    // locks and are not read-only safe.
    if has_row_lock(tokens) {
        return Err(CoreError::ReadOnlyViolation(
            "statement is not read-only".into(),
        ));
    }

    if tokens
        .iter()
        .any(|token| POSTGRES_FORBIDDEN_KEYWORDS.contains(&token.as_str()))
    {
        return Err(CoreError::ReadOnlyViolation(
            "statement is not read-only".into(),
        ));
    }

    Ok(())
}

/// Applies the ClickHouse-specific token rules.
fn check_clickhouse_statement(tokens: &[String], cleaned: &str) -> CoreResult<()> {
    let first = tokens.first().map(String::as_str);
    let has_unsafe_clause =
        clickhouse_has_settings_clause(cleaned) || clickhouse_has_external_table_function(cleaned);
    let has_parallel_with = tokens
        .windows(2)
        .any(|window| window[0] == "PARALLEL" && window[1] == "WITH");
    let has_forbidden_keyword = |skip_create: bool| {
        tokens.iter().skip(1).any(|token| {
            !(skip_create && token == "CREATE")
                && CLICKHOUSE_FORBIDDEN_KEYWORDS.contains(&token.as_str())
        })
    };

    // `SHOW CREATE TABLE` is read-only even though it contains the `CREATE` keyword; every other
    // forbidden keyword (such as `INTO` or `OUTFILE`) still rejects the statement.
    if first == Some("SHOW") {
        if has_unsafe_clause || has_parallel_with || has_forbidden_keyword(true) {
            return Err(CoreError::ReadOnlyViolation(
                "statement is not read-only".into(),
            ));
        }
        return Ok(());
    }

    let explain_analyze = first == Some("EXPLAIN") && tokens.iter().any(|token| token == "ANALYZE");

    if explain_analyze || has_unsafe_clause || has_parallel_with || has_forbidden_keyword(false) {
        return Err(CoreError::ReadOnlyViolation(
            "statement is not read-only".into(),
        ));
    }

    Ok(())
}

fn is_clickhouse_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_clickhouse_whitespace(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '\u{180E}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'
        )
}

fn skip_clickhouse_whitespace(sql: &str) -> &str {
    sql.trim_start_matches(is_clickhouse_whitespace)
}

fn previous_clickhouse_non_whitespace(sql: &str) -> Option<char> {
    sql.chars().rev().find(|ch| !is_clickhouse_whitespace(*ch))
}

fn next_clickhouse_word(sql: &str, mut index: usize) -> Option<(String, usize)> {
    let bytes = sql.as_bytes();
    loop {
        if index >= bytes.len() {
            return None;
        }
        let ch = sql[index..].chars().next()?;
        if is_clickhouse_whitespace(ch) {
            index += ch.len_utf8();
        } else {
            break;
        }
    }
    let start = index;
    while index < bytes.len() && is_clickhouse_word_byte(bytes[index]) {
        index += 1;
    }
    (index > start).then(|| (sql[start..index].to_ascii_uppercase(), index))
}

/// Whether `sql[..dot_index]` ends with a real ClickHouse identifier (ignoring whitespace)
/// followed by the dot at `dot_index`. A numeric literal such as `1.` is not an identifier.
fn clickhouse_identifier_before_dot(sql: &str, dot_index: usize) -> bool {
    let before = sql[..dot_index].trim_end_matches(is_clickhouse_whitespace);
    let identifier_len = before
        .chars()
        .rev()
        .take_while(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$'))
        .map(char::len_utf8)
        .sum::<usize>();
    let identifier = &before[before.len() - identifier_len..];
    identifier
        .chars()
        .next()
        .is_some_and(|first| first.is_alphabetic() || first == '_')
}

fn is_clickhouse_query_clause_keyword(word: &str) -> bool {
    matches!(
        word,
        "FROM"
            | "WHERE"
            | "GROUP"
            | "HAVING"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "AS"
            | "AND"
            | "OR"
            | "SELECT"
            | "WITH"
            | "JOIN"
            | "LEFT"
            | "RIGHT"
            | "INNER"
            | "OUTER"
            | "FULL"
            | "CROSS"
            | "ON"
            | "USING"
            | "SETTINGS"
            | "FORMAT"
            | "INTO"
            | "PREWHERE"
            | "QUALIFY"
            | "WINDOW"
            | "SAMPLE"
            | "ARRAY"
            | "VALUES"
    )
}

/// Detects a ClickHouse `SETTINGS name [= value]` clause without blocking names like
/// `system.settings` or a `settings` column.
fn clickhouse_has_settings_clause(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if !is_clickhouse_word_byte(bytes[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && is_clickhouse_word_byte(bytes[index]) {
            index += 1;
        }
        let word = &sql[start..index];
        if !word.eq_ignore_ascii_case("SETTINGS") {
            continue;
        }
        let previous_non_whitespace = sql[..start]
            .char_indices()
            .rev()
            .find(|(_, ch)| !is_clickhouse_whitespace(*ch));
        if let Some((dot_index, '.')) = previous_non_whitespace
            && clickhouse_identifier_before_dot(sql, dot_index)
        {
            continue;
        }
        let Some((next_word, next_end)) = next_clickhouse_word(sql, index) else {
            continue;
        };
        if skip_clickhouse_whitespace(&sql[next_end..]).starts_with('=') {
            return true;
        }
        // ClickHouse also accepts a bare boolean form such as `SETTINGS some_bool`.
        if !is_clickhouse_query_clause_keyword(&next_word) {
            return true;
        }
    }
    false
}

/// Detects calls to ClickHouse table functions that reach external files or services.
fn clickhouse_has_external_table_function(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if !is_clickhouse_word_byte(bytes[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && is_clickhouse_word_byte(bytes[index]) {
            index += 1;
        }
        let word = &sql[start..index];
        if word.eq_ignore_ascii_case("__QIDENT__") {
            if skip_clickhouse_whitespace(&sql[index..]).starts_with('(') {
                return true;
            }
            continue;
        }
        if !CLICKHOUSE_EXTERNAL_TABLE_FUNCTIONS
            .iter()
            .any(|name| word.eq_ignore_ascii_case(name))
        {
            continue;
        }
        if previous_clickhouse_non_whitespace(&sql[..start]).is_some_and(|previous| previous == '.')
        {
            continue;
        }
        if skip_clickhouse_whitespace(&sql[index..]).starts_with('(') {
            return true;
        }
    }
    false
}

/// Applies the MySQL-specific token rules.
fn check_mysql_statement(tokens: &[String]) -> CoreResult<()> {
    let first = tokens.first().map(String::as_str);
    // `SHOW` never writes, and `SHOW CREATE TABLE` must not trip over the keyword list.
    if first == Some("SHOW") {
        return Ok(());
    }

    // `EXPLAIN ANALYZE` runs the statement; `DESCRIBE` and `DESC` are synonyms of `EXPLAIN`.
    let explain_analyze = matches!(first, Some("EXPLAIN" | "DESCRIBE" | "DESC"))
        && tokens.iter().any(|token| token == "ANALYZE");
    let next_value = tokens
        .windows(3)
        .any(|window| window[0] == "NEXT" && window[1] == "VALUE" && window[2] == "FOR");

    if explain_analyze
        || next_value
        || has_row_lock(tokens)
        || tokens
            .iter()
            .any(|token| MYSQL_FORBIDDEN_KEYWORDS.contains(&token.as_str()))
    {
        return Err(CoreError::ReadOnlyViolation(
            "statement is not read-only".into(),
        ));
    }

    Ok(())
}

/// Applies the T-SQL-specific token rules.
fn check_tsql_statement(tokens: &[String]) -> CoreResult<()> {
    // T-SQL does not require semicolons, so a `SET` can follow another statement in the same token
    // stream. Every occurrence must be a safe option; `SELECT 1 SET NOCOUNT ON` is fine while
    // `SELECT 1 SET IMPLICIT_TRANSACTIONS ON` must be rejected.
    for (index, token) in tokens.iter().enumerate() {
        if token == "SET" && !tsql_set_is_safe(&tokens[index..]) {
            return Err(CoreError::ReadOnlyViolation(
                "statement is not read-only".into(),
            ));
        }
    }

    if tokens.iter().any(|token| {
        token.starts_with("SP_")
            || token.starts_with("XP_")
            || TSQL_FORBIDDEN_KEYWORDS.contains(&token.as_str())
    }) {
        return Err(CoreError::ReadOnlyViolation(
            "statement is not read-only".into(),
        ));
    }

    Ok(())
}

/// Whether a `SET` statement only touches safe session options.
///
/// `tokens` starts at the `SET` keyword, which may follow another statement without a semicolon.
fn tsql_set_is_safe(tokens: &[String]) -> bool {
    if tokens.len() < 3 {
        return false;
    }

    let option = tokens[1].as_str();
    if option == "TRANSACTION" {
        return tokens.get(2).is_some_and(|token| token == "ISOLATION")
            && tokens.get(3).is_some_and(|token| token == "LEVEL");
    }

    TSQL_SAFE_SET_OPTIONS.contains(&option)
        || TSQL_SAFE_SET_PREFIXES
            .iter()
            .any(|prefix| option.starts_with(prefix))
}

/// Detects `FOR UPDATE`/`FOR SHARE`/`FOR NO KEY UPDATE`/`FOR KEY SHARE` locking clauses.
fn has_row_lock(tokens: &[String]) -> bool {
    tokens.windows(2).any(|pair| {
        pair[0] == "FOR" && matches!(pair[1].as_str(), "UPDATE" | "SHARE" | "NO" | "KEY")
    })
}

/// Quote/comment state carried across lines while scanning for `GO` separators.
#[derive(Debug, Clone, Copy, Default)]
struct ScanState {
    single_quoted: bool,
    double_quoted: bool,
    block_depth: usize,
}

/// Replaces literals and comments in `line` with spaces, carrying `state` across lines.
///
/// The returned text keeps the line's length (in characters) so callers can still reason about
/// positions, while every construct that could hide a `GO` token becomes blank.
fn sanitize_line(line: &str, state: &mut ScanState) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();

    while let Some(current) = chars.next() {
        if state.block_depth > 0 {
            if current == '/' && chars.peek() == Some(&'*') {
                chars.next();
                state.block_depth += 1;
                out.push_str("  ");
            } else if current == '*' && chars.peek() == Some(&'/') {
                chars.next();
                state.block_depth -= 1;
                out.push_str("  ");
            } else {
                out.push(' ');
            }
            continue;
        }

        if state.single_quoted {
            out.push(' ');
            if current == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    out.push(' ');
                } else {
                    state.single_quoted = false;
                }
            }
            continue;
        }

        if state.double_quoted {
            out.push(' ');
            if current == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    out.push(' ');
                } else {
                    state.double_quoted = false;
                }
            }
            continue;
        }

        match current {
            '\'' => {
                state.single_quoted = true;
                out.push(' ');
            }
            '"' => {
                state.double_quoted = true;
                out.push(' ');
            }
            '-' if chars.peek() == Some(&'-') => {
                chars.next();
                out.push_str("  ");
                while let Some(ch) = chars.peek().copied() {
                    if ch == '\r' || ch == '\n' {
                        break;
                    }
                    chars.next();
                    out.push(' ');
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                state.block_depth = 1;
                out.push_str("  ");
            }
            _ => out.push(current),
        }
    }

    out
}

/// Whether a sanitized line is a `GO` or `GO <count>` batch separator.
fn is_go_line(line: &str) -> bool {
    let mut parts = line.split_whitespace();
    let Some(keyword) = parts.next() else {
        return false;
    };
    if !keyword.eq_ignore_ascii_case("GO") {
        return false;
    }

    match parts.next() {
        None => true,
        Some(count) => count.bytes().all(|byte| byte.is_ascii_digit()) && parts.next().is_none(),
    }
}

/// Pushes `batch` onto `batches` unless it is empty after trimming.
fn push_batch<'a>(batches: &mut Vec<&'a str>, batch: &'a str) {
    let trimmed = batch.trim();
    if !trimmed.is_empty() {
        batches.push(trimmed);
    }
}

/// Removes line comments, block comments (including nested ones), single-quoted literals,
/// double-quoted literals/identifiers and dollar-quoted strings, replacing each with a single
/// space so tokens cannot merge.
///
/// In [`Dialect::TSql`] `[` ... `]` delimited identifiers are skipped as well (with `]]` as the
/// escaped closing bracket) and Postgres dollar-quoting is disabled, matching the quoting rules of
/// SQL Server. This keeps `[a--b]` from opening a comment and `[it's]` from opening a string.
/// Quoted T-SQL identifiers are replaced with a `__QIDENT__` placeholder token instead of blank
/// space so a bare procedure call such as `[dbo].[p]` is still visible as the first token of its
/// statement, while `[commit]` in column position stays an ordinary identifier to the guard.
///
/// The scanner is deliberately conservative. Constructs whose meaning differs between database
/// dialects (backslash escapes, `#` comments, backtick identifiers) are rejected instead of being
/// guessed at, so two different servers can never disagree about where a literal ends.
fn strip_literals_and_comments(sql: &str, dialect: Dialect, strict: bool) -> CoreResult<String> {
    if dialect == Dialect::MySql {
        return strip_mysql_literals_and_comments(sql);
    }
    if dialect == Dialect::ClickHouse {
        return strip_clickhouse_literals_and_comments(sql);
    }

    let chars: Vec<char> = sql.chars().collect();
    let mut cleaned = String::with_capacity(sql.len());
    let mut i = 0;

    while i < chars.len() {
        match chars[i] {
            '-' if chars.get(i + 1) == Some(&'-') => {
                i += 2;
                while i < chars.len() && chars[i] != '\n' && chars[i] != '\r' {
                    i += 1;
                }
                cleaned.push(' ');
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                let mut depth = 1usize;
                while i < chars.len() && depth > 0 {
                    if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                        depth += 1;
                        i += 2;
                    } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if depth > 0 {
                    return Err(CoreError::ReadOnlyViolation(
                        "statement is not read-only".into(),
                    ));
                }
                cleaned.push(' ');
            }
            // T-SQL delimited identifier. Postgres has no such quoting, so the same scanner is
            // only applied to the T-SQL dialect.
            '[' if dialect == Dialect::TSql => {
                i += 1;
                loop {
                    let Some(&current) = chars.get(i) else {
                        // Unterminated identifier; refuse to guess what the server would do.
                        return Err(CoreError::ReadOnlyViolation(
                            "statement is not read-only".into(),
                        ));
                    };
                    if current == ']' {
                        if chars.get(i + 1) == Some(&']') {
                            // `]]` is an escaped closing bracket inside the identifier.
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                cleaned.push_str(" __QIDENT__ ");
            }
            '$' if dialect == Dialect::Postgres => {
                if let Some(delimiter_len) = dollar_quote_delimiter_len(&chars[i..]) {
                    let delimiter = &chars[i..i + delimiter_len];
                    i += delimiter_len;
                    let mut closed = false;
                    while i + delimiter.len() <= chars.len() {
                        if &chars[i..i + delimiter.len()] == delimiter {
                            i += delimiter.len();
                            closed = true;
                            break;
                        }
                        i += 1;
                    }
                    if !closed {
                        // Unterminated dollar-quoted string; refuse to guess what the server
                        // would do with the rest of the input.
                        return Err(CoreError::ReadOnlyViolation(
                            "statement is not read-only".into(),
                        ));
                    }
                    cleaned.push(' ');
                } else {
                    // Not a dollar-quote opener (for example the `$1` parameter placeholder).
                    cleaned.push('$');
                    i += 1;
                }
            }
            quote @ ('\'' | '"') => {
                let single_quoted = quote == '\'';
                i += 1;
                loop {
                    let Some(&current) = chars.get(i) else {
                        // Unterminated literal; refuse to guess what the server would do.
                        return Err(CoreError::ReadOnlyViolation(
                            "statement is not read-only".into(),
                        ));
                    };
                    if current == quote {
                        if chars.get(i + 1) == Some(&quote) {
                            // Doubled quote is an escaped quote inside the literal.
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else if single_quoted && current == '\\' {
                        if dialect == Dialect::TSql && !strict {
                            // T-SQL string literals do not use backslash escapes, so paths such
                            // as 'C:\temp' are scanned as ordinary text.
                            i += 1;
                        } else {
                            // Postgres `E'...'` strings and MySQL string literals treat backslashes
                            // as escapes while standard strings do not. Rejecting any backslash
                            // keeps quote pairing unambiguous across dialects.
                            return Err(CoreError::ReadOnlyViolation(
                                "statement is not read-only".into(),
                            ));
                        }
                    } else {
                        i += 1;
                    }
                }
                if dialect == Dialect::TSql && !single_quoted {
                    cleaned.push_str(" __QIDENT__ ");
                } else {
                    cleaned.push(' ');
                }
            }
            // Backtick identifiers are MySQL syntax. `#` line comments are MySQL syntax and
            // also invalid outside quoted identifiers in read-only T-SQL. Postgres treats `#`
            // as an operator/identifier character, so stripping it could hide statements from
            // the guard (`#` is Postgres XOR). Reject them unless T-SQL relaxed scanning is
            // explicitly requested (writable actual plans may reference `#temp` tables).
            '`' => {
                return Err(CoreError::ReadOnlyViolation(
                    "statement is not read-only".into(),
                ));
            }
            '#' if dialect == Dialect::TSql && !strict => {
                cleaned.push('#');
                i += 1;
            }
            '#' => {
                return Err(CoreError::ReadOnlyViolation(
                    "statement is not read-only".into(),
                ));
            }
            current => {
                cleaned.push(current);
                i += 1;
            }
        }
    }

    Ok(cleaned)
}

/// MySQL counterpart of [`strip_literals_and_comments`].
///
/// Executable comments, unterminated regions and strings whose end depends on the session's SQL
/// mode are rejected. Backslashes elsewhere in a string, such as `LIKE '%\_%'`, are accepted. A
/// space is added after every number, because the server may start a new word there.
fn strip_mysql_literals_and_comments(sql: &str) -> CoreResult<String> {
    let mut cleaned = String::with_capacity(sql.len());
    let mut index = 0;

    while let Some(current) = sql[index..].chars().next() {
        let Some(span) = scan_mysql_span(sql.as_bytes(), index) else {
            let Some((kind, end)) = scan_mysql_word(sql.as_bytes(), index) else {
                cleaned.push(current);
                index += current.len_utf8();
                continue;
            };
            if kind == MySqlWordKind::BrokenNumber {
                return Err(CoreError::ReadOnlyViolation(
                    "statement is not read-only".into(),
                ));
            }
            cleaned.push_str(&sql[index..end]);
            if kind == MySqlWordKind::Number {
                cleaned.push(' ');
            }
            index = end;
            continue;
        };
        if span.kind == MySqlSpanKind::ExecutableComment || !span.closed || span.ambiguous {
            return Err(CoreError::ReadOnlyViolation(
                "statement is not read-only".into(),
            ));
        }
        match span.kind {
            // Built-in functions can be called by their quoted name.
            MySqlSpanKind::QuotedIdent
                if matches!(
                    sql[index + 1..span.end - 1].to_ascii_uppercase().as_str(),
                    "GET_LOCK" | "LOAD_FILE"
                ) =>
            {
                cleaned.push(' ');
                cleaned.push_str(&sql[index + 1..span.end - 1]);
                cleaned.push(' ');
            }
            MySqlSpanKind::QuotedIdent => cleaned.push_str(" __QIDENT__ "),
            _ => cleaned.push(' '),
        }
        index = span.end;
    }

    Ok(cleaned)
}

/// ClickHouse counterpart of [`strip_literals_and_comments`].
///
/// Comments and string literals become spaces; quoted identifiers become `__QIDENT__` so a quoted
/// keyword cannot trip the forbidden-token list while a quoted first identifier is still visible.
/// Unterminated regions and nested block comments are rejected conservatively.
fn strip_clickhouse_literals_and_comments(sql: &str) -> CoreResult<String> {
    let bytes = sql.as_bytes();
    let mut cleaned = String::with_capacity(sql.len());
    let mut index = 0usize;

    while index < sql.len() {
        if let Some(span) = scan_clickhouse_span(bytes, index) {
            if !span.closed || span.ambiguous {
                return Err(CoreError::ReadOnlyViolation(
                    "statement is not read-only".into(),
                ));
            }
            match span.kind {
                ClickHouseSpanKind::QuotedIdent => cleaned.push_str(" __QIDENT__ "),
                ClickHouseSpanKind::Comment | ClickHouseSpanKind::String => cleaned.push(' '),
            }
            index = span.end;
            continue;
        }
        let Some(current) = sql[index..].chars().next() else {
            break;
        };
        cleaned.push(current);
        index += current.len_utf8();
    }

    Ok(cleaned)
}

/// Returns the length (in `char`s) of a Postgres dollar-quote opening delimiter at the start of
/// `rest`, if there is one.
///
/// Accepts `$$` and `$tag$`, where `tag` follows unquoted identifier rules: it cannot start with a
/// digit and contains only letters, digits and underscores. This deliberately does not match
/// placeholders such as `$1`.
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

/// Splits a cleaned statement into uppercase alphanumeric tokens.
fn tokenize(statement: &str) -> Vec<String> {
    statement
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|token| !token.is_empty())
        .map(|token| token.to_ascii_uppercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(sql: &str) {
        ensure_read_only(sql)
            .unwrap_or_else(|err| panic!("expected `{sql}` to be allowed, got {err:?}"));
    }

    fn blocked(sql: &str) {
        assert!(
            matches!(ensure_read_only(sql), Err(CoreError::ReadOnlyViolation(_))),
            "expected `{sql}` to be rejected"
        );
    }

    fn allowed_tsql(sql: &str) {
        ensure_read_only_dialect(sql, Dialect::TSql)
            .unwrap_or_else(|err| panic!("expected `{sql}` to be allowed, got {err:?}"));
    }

    fn blocked_tsql(sql: &str) {
        assert!(
            matches!(
                ensure_read_only_dialect(sql, Dialect::TSql),
                Err(CoreError::ReadOnlyViolation(_))
            ),
            "expected `{sql}` to be rejected"
        );
    }

    fn allowed_mysql(sql: &str) {
        ensure_read_only_dialect(sql, Dialect::MySql)
            .unwrap_or_else(|err| panic!("expected `{sql}` to be allowed, got {err:?}"));
    }

    fn blocked_mysql(sql: &str) {
        assert!(
            matches!(
                ensure_read_only_dialect(sql, Dialect::MySql),
                Err(CoreError::ReadOnlyViolation(_))
            ),
            "expected `{sql}` to be rejected"
        );
    }

    #[test]
    fn mysql_allows_reads() {
        allowed_mysql("");
        allowed_mysql("# only a comment");
        allowed_mysql("SELECT * FROM `order` LIMIT 5, 10;");
        allowed_mysql("SELECT `update`, `a``b` FROM `delete`");
        allowed_mysql("WITH x AS (SELECT 1) SELECT * FROM x");
        allowed_mysql("TABLE users");
        allowed_mysql("SHOW TABLES");
        allowed_mysql("SHOW CREATE TABLE users");
        allowed_mysql("DESCRIBE users");
        allowed_mysql("EXPLAIN FORMAT=JSON SELECT 1");
        allowed_mysql("SELECT REPLACE(name, 'a', 'b'), TRUNCATE(1.23, 1) FROM users");
        allowed_mysql("SELECT 5--1");
        allowed_mysql("SELECT /*+ MAX_EXECUTION_TIME(1000) */ 1");
    }

    #[test]
    fn mysql_ignores_write_keywords_in_literals_and_comments() {
        allowed_mysql("SELECT 'DELETE FROM t; DROP TABLE t'");
        allowed_mysql("SELECT \"DROP TABLE t\"");
        allowed_mysql("SELECT 1 # DELETE FROM t");
        allowed_mysql("SELECT 1 -- DELETE FROM t\n");
        allowed_mysql("SELECT 1 /* DELETE FROM t */");
        allowed_mysql(r"SELECT * FROM t WHERE name LIKE '%\_x%'");
        allowed_mysql(r"SELECT 'C:\\temp'");
    }

    #[test]
    fn mysql_blocks_writes() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "REPLACE INTO t VALUES (1)",
            "UPDATE t SET a = 1",
            "DELETE FROM t",
            "TRUNCATE t",
            "DROP TABLE t",
            "CREATE TABLE t (id int)",
            "SET SESSION TRANSACTION READ WRITE",
            "START TRANSACTION",
            "CALL p()",
            "DO SLEEP(1)",
            "HANDLER t OPEN",
            "LOAD DATA INFILE 'x' INTO TABLE t",
            "PREPARE s FROM 'DELETE FROM t'",
            "BEGIN NOT ATOMIC DELETE FROM t; END",
            "WITH x AS (SELECT 1) DELETE FROM t",
            "SELECT 1; DELETE FROM t",
            "SELECT * FROM t INTO OUTFILE '/tmp/x'",
            "SELECT * FROM t FOR UPDATE",
            "SELECT * FROM t LOCK IN SHARE MODE",
            "SELECT NEXTVAL(s)",
            "SELECT NEXT VALUE FOR s",
            "SELECT SETVAL(s, 5)",
            "EXPLAIN ANALYZE SELECT 1",
            "DESC ANALYZE SELECT 1",
            "ANALYZE SELECT 1",
            "`p`()",
        ] {
            blocked_mysql(sql);
        }
    }

    #[test]
    fn mysql_blocks_statements_hidden_by_other_dialects_rules() {
        // `--1` is arithmetic, so the rest of the line is code.
        blocked_mysql("SELECT 5--1; DELETE FROM t");
        // Block comments do not nest, so the first `*/` closes the comment.
        blocked_mysql("SELECT 1 /* /* */; DELETE FROM t /* */ */");
        // Executable comments run.
        blocked_mysql("SELECT 1 /*!; DELETE FROM t */");
        blocked_mysql("/*!50000 DELETE FROM t */");
        blocked_mysql("SELECT 1 /*M!100100 ; DELETE FROM t */");
        // A carriage return does not end a line comment, so the quote after it is not a string.
        blocked_mysql("SELECT 1 -- \r '\n; DELETE FROM t; -- '");
    }

    #[test]
    fn mysql_splits_numbers_from_the_words_that_follow() {
        for number in ["1.0", ".5", "1.", "1e1", "1E+1", "1.e1", "1.5e-1", "\\N"] {
            blocked_mysql(&format!("SELECT {number}INTO OUTFILE '/tmp/x'"));
            blocked_mysql(&format!("SELECT * FROM t WHERE a = {number}FOR UPDATE"));
            blocked_mysql(&format!("SELECT * FROM t WHERE a = {number}FOR SHARE"));
            blocked_mysql(&format!("SELECT * FROM t LIMIT {number}LOCK IN SHARE MODE"));
            allowed_mysql(&format!("SELECT {number}FROM t"));
        }
        // MySQL drops an exponent without digits before `.` and `(`, which hides names.
        blocked_mysql("SELECT * FROM other 1.e.users");
        blocked_mysql("SELECT f 1.e(5)");
        // These are names or plain arithmetic.
        allowed_mysql("SELECT t1.e, 1into, t.5for FROM t1");
        allowed_mysql("SELECT 0x41, 1.5, 2e3 + 1, 1.5e-3 FROM 1db.t");
    }

    #[test]
    fn mysql_blocks_functions_that_lock_or_read_files() {
        blocked_mysql("SELECT GET_LOCK('x', 1)");
        blocked_mysql("SELECT load_file ('/etc/passwd')");
        blocked_mysql("SELECT`load_file`('/etc/passwd')");
        blocked_mysql("SELECT `Get_Lock`('x', 1)");
        allowed_mysql("SELECT 'GET_LOCK', IS_FREE_LOCK('x')");
    }

    #[test]
    fn mysql_blocks_ambiguous_or_unterminated_text() {
        blocked_mysql(r"SELECT '\'; DELETE FROM t; -- '");
        blocked_mysql(r"SELECT 'a\\'; DELETE FROM t");
        blocked_mysql(r#"SELECT "\"; DELETE FROM t; -- ""#);
        blocked_mysql("SELECT 'open");
        blocked_mysql("SELECT `open");
        blocked_mysql("SELECT 1 /* open");
    }

    #[test]
    fn allows_empty_and_comment_only_input() {
        allowed("");
        allowed("   \n\t ");
        allowed(";");
        allowed(" ; ; ");
        allowed("-- just a comment");
        allowed("/* just a comment */");
        allowed("/* TODO */  -- later\n");
    }

    #[test]
    fn allows_simple_reads() {
        allowed("SELECT 1");
        allowed("select id, name from users where id = 1");
        allowed("SELECT * FROM users ORDER BY created_at DESC");
    }

    #[test]
    fn allows_cte_reads() {
        allowed("WITH x AS (SELECT 1) SELECT * FROM x");
        allowed("WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t) SELECT n FROM t");
    }

    #[test]
    fn allows_explain_without_analyze() {
        allowed("EXPLAIN SELECT * FROM users");
        allowed("EXPLAIN (FORMAT JSON) SELECT 1");
        allowed("explain verbose select 1");
    }

    #[test]
    fn allows_metadata_statements() {
        allowed("SHOW search_path");
        allowed("VALUES (1), (2)");
        allowed("TABLE users");
        allowed("DESCRIBE users");
        allowed("DESC users");
    }

    #[test]
    fn blocks_set_statements() {
        blocked("SET search_path = public");
        blocked("SET statement_timeout = 0;");
        blocked("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY");
        blocked("SET default_transaction_read_only = off");
        blocked("SET ROLE admin");
        blocked("SET SESSION AUTHORIZATION admin");
    }

    #[test]
    fn allows_write_keywords_inside_string_literals() {
        allowed("SELECT 'DROP TABLE users' AS s");
        allowed("SELECT * FROM t WHERE name = 'x; DELETE FROM t; DROP TABLE t'");
        allowed("SELECT 'it''s still fine'");
    }

    #[test]
    fn allows_write_keywords_inside_comments() {
        allowed("-- DELETE FROM users\nSELECT 1");
        allowed("/* INSERT INTO users VALUES (1) */ SELECT 1");
        allowed("SELECT 1 /* ; DROP TABLE users */");
        allowed("/* nested /* DROP TABLE users */ still a comment */ SELECT 1");
        allowed("SELECT 1 -- ; DROP TABLE users\n");
    }

    #[test]
    fn allows_write_keywords_inside_quoted_identifiers() {
        allowed("SELECT \"delete\" FROM t");
        allowed("SELECT t.\"update\" FROM t");
        allowed("SELECT \"a;b\" FROM t");
    }

    #[test]
    fn allows_leading_parenthesized_select() {
        allowed("(SELECT 1)");
    }

    #[test]
    fn allows_comment_separated_statements() {
        allowed("/* first */ SELECT 1 /* second */; /* third */ SELECT 2");
    }

    #[test]
    fn blocks_plain_writes() {
        blocked("INSERT INTO t VALUES (1)");
        blocked("insert into t values (1)");
        blocked("UPDATE t SET a = 1");
        blocked("DELETE FROM t");
        blocked("MERGE INTO t USING s ON t.id = s.id");
        blocked("REPLACE INTO t VALUES (1)");
        blocked("UPSERT INTO t VALUES (1)");
    }

    #[test]
    fn blocks_ddl() {
        blocked("DROP TABLE t");
        blocked("ALTER TABLE t ADD COLUMN c int");
        blocked("CREATE TABLE t (id int)");
        blocked("CREATE INDEX i ON t (id)");
        blocked("TRUNCATE t");
        blocked("GRANT SELECT ON t TO u");
        blocked("REVOKE SELECT ON t FROM u");
        blocked("ATTACH DATABASE 'x.db' AS x");
        blocked("DETACH DATABASE x");
        blocked("PRAGMA table_info(t)");
        blocked("REINDEX");
        blocked("VACUUM t");
        blocked("LOCK TABLE t");
    }

    #[test]
    fn blocks_procedural_and_transaction_statements() {
        blocked("EXEC sp_who");
        blocked("EXECUTE stmt");
        blocked("CALL refresh_stats()");
        blocked("COPY t FROM 'data.csv'");
        blocked("BEGIN");
        blocked("BEGIN; SELECT 1");
        blocked("COMMIT");
        blocked("ROLLBACK");
        blocked("SAVEPOINT a");
        blocked("DO $$ BEGIN DELETE FROM t; END $$");
    }

    #[test]
    fn blocks_select_into() {
        blocked("SELECT * INTO copy FROM t");
        blocked("SELECT * INTO OUTFILE '/tmp/x' FROM t");
    }

    #[test]
    fn blocks_data_modifying_ctes() {
        blocked("WITH cte AS (DELETE FROM t RETURNING *) SELECT * FROM cte");
        blocked("WITH cte AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM cte");
        blocked("WITH cte AS (UPDATE t SET a = 1 RETURNING *) SELECT * FROM cte");
    }

    #[test]
    fn blocks_explain_analyse_and_for_share() {
        blocked("EXPLAIN ANALYZE SELECT 1");
        blocked("EXPLAIN (ANALYZE, BUFFERS) SELECT 1");
        blocked("explain (analyze) select 1");
        blocked("EXPLAIN ANALYSE SELECT 1");
        blocked("explain (analyse) select 1");
        blocked("SELECT * FROM t FOR SHARE");
        blocked("SELECT * FROM t FOR KEY SHARE");
        blocked("SELECT * FROM t FOR NO KEY UPDATE");
        allowed("SELECT share, key FROM t");
    }

    #[test]
    fn blocks_postgres_dollar_quoted_bypasses() {
        // `$$'$$` used to desynchronize quote tracking; the DELETE is still seen and rejected.
        blocked("SELECT $$'$$; DELETE FROM t; SELECT $$'$$");
        blocked("SELECT $tag$'$tag$; DELETE FROM t; SELECT $tag$'$tag$");
        blocked("SELECT $$unterminated");
        blocked("SELECT $tag$ unterminated");
    }

    #[test]
    fn allows_read_only_dollar_quoted_literals() {
        allowed("SELECT $$DELETE FROM t$$");
        allowed("SELECT $tag$; INSERT INTO t; $tag$");
        allowed("SELECT $tag$ ; DROP TABLE t; $tag$");
        allowed("SELECT * FROM t WHERE id = $1");
        allowed("SELECT $1 AS a, $2 AS b");
    }

    #[test]
    fn blocks_backslash_escaped_strings() {
        // `E'\''` is a single quote followed by an escaped quote in PostgreSQL; rejecting the
        // backslash prevents the trailing `--'` from hiding the DELETE.
        blocked("SELECT E'\\''; DELETE FROM t; --'");
        blocked("SELECT e'\\''; DELETE FROM t; --'");
        blocked("SELECT 'a\\'b'; DELETE FROM t; SELECT 'x'");
        blocked("SELECT 'C:\\temp'");
    }

    #[test]
    fn blocks_mysql_hash_comments() {
        blocked("SELECT 1 # '\n; DELETE FROM t; -- '");
        blocked("SELECT 1 # 2; DELETE FROM t");
        blocked("# comment\nDELETE FROM t");
    }

    #[test]
    fn blocks_backtick_identifiers() {
        blocked("SELECT `a'b`; DELETE FROM t; SELECT 'x'");
        blocked("SELECT `name` FROM t");
    }

    #[test]
    fn blocks_multi_statement_scripts() {
        blocked("SELECT 1; DROP TABLE x");
        blocked("SELECT 1;DELETE FROM t");
        blocked("SELECT 1; /* harmless */ DROP TABLE x");
        blocked("SET search_path = public; DROP TABLE x");
    }

    #[test]
    fn blocks_keywords_hidden_in_nested_constructs() {
        blocked("SELECT 1 /* comment */ ; /* another */ DELETE FROM t");
        blocked("SELECT 1;--x\nUPDATE t SET a = 1");
    }

    #[test]
    fn blocks_unknown_statement_prefixes() {
        blocked("NOT A QUERY");
        blocked("DO SOMETHING");
        blocked("TRUNCATE t");
    }

    #[test]
    fn blocks_unterminated_literals_and_comments() {
        blocked("SELECT 'unterminated");
        blocked("SELECT \"unterminated");
        blocked("SELECT 1 /* unterminated");
    }

    #[test]
    fn blocks_select_for_update() {
        blocked("SELECT * FROM t FOR UPDATE");
    }

    #[test]
    fn blocks_write_keywords_as_standalone_tokens() {
        blocked("SELECT update FROM t");
        blocked("SELECT * FROM t WHERE delete = 1");
        blocked("SELECT 1 AS into");
    }

    #[test]
    fn allows_identifiers_containing_keywords() {
        allowed("SELECT delete_flag, updated_at, created_by FROM t");
        allowed("SELECT * FROM update_log");
        allowed("SELECT upserted FROM t");
    }

    #[test]
    fn allows_comments_between_tokens() {
        allowed("SELECT/**/1");
        allowed("SELECT /* c */ * FROM t -- trailing");
    }

    #[test]
    fn blocks_keywords_split_by_comments() {
        blocked("DR/**/OP TABLE t");
        blocked("SEL/**/ECT 1; DEL/**/ETE FROM t");
    }

    #[test]
    fn enforce_returns_effective_read_only_flag() {
        let read = QueryRequest::new("SELECT * FROM users");

        assert!(!enforce(&read, false).unwrap());
        assert!(enforce(&read, true).unwrap());

        let write = QueryRequest::new("DELETE FROM users");
        assert!(!enforce(&write, false).unwrap());
        assert!(matches!(
            enforce(&write, true),
            Err(CoreError::ReadOnlyViolation(_))
        ));
    }

    #[test]
    fn enforce_rejects_writes_for_read_only_requests() {
        let request = QueryRequest::new("UPDATE users SET name = 'x'").with_read_only(true);
        assert!(matches!(
            enforce(&request, false),
            Err(CoreError::ReadOnlyViolation(_))
        ));

        let allowed = QueryRequest::new("SELECT count(*) FROM users").with_read_only(true);
        assert!(enforce(&allowed, false).unwrap());
    }

    #[test]
    fn allows_tsql_reads() {
        allowed_tsql("SELECT 1");
        allowed_tsql("SELECT TOP (10) * FROM [dbo].[users]");
        allowed_tsql("SELECT * FROM users WITH (NOLOCK)");
        allowed_tsql("WITH x AS (SELECT 1 AS n) SELECT n FROM x");
        allowed_tsql("WITH a AS (SELECT 1 AS n), b AS (SELECT n FROM a) SELECT * FROM b");
        allowed_tsql("DECLARE @total int = 0; SELECT @total");
        allowed_tsql("DECLARE @name nvarchar(50) = N'x'; SELECT @name");
        allowed_tsql("PRINT 'hello'");
        allowed_tsql("(SELECT 1)");
        allowed_tsql("SELECT 'DROP TABLE t' AS s");
        allowed_tsql("-- DELETE FROM t\nSELECT 1");
        allowed_tsql("/* MERGE INTO t */ SELECT 1");
        allowed_tsql("SELECT delete_flag, updated_at FROM t");
    }

    #[test]
    fn allows_safe_tsql_session_options() {
        allowed_tsql("SET NOCOUNT ON");
        allowed_tsql("set nocount on");
        allowed_tsql("SET ANSI_NULLS ON");
        allowed_tsql("SET ANSI_WARNINGS OFF");
        allowed_tsql("SET ANSI_PADDING ON");
        allowed_tsql("SET LANGUAGE us_english");
        allowed_tsql("SET DATEFORMAT ymd");
        allowed_tsql("SET QUOTED_IDENTIFIER ON");
        allowed_tsql("SET ARITHABORT ON");
        allowed_tsql("SET TRANSACTION ISOLATION LEVEL READ COMMITTED");
        allowed_tsql("SET TRANSACTION ISOLATION LEVEL SNAPSHOT; SELECT 1");
        allowed_tsql("SET NOCOUNT ON; SET ANSI_NULLS ON; SELECT 1");
    }

    #[test]
    fn blocks_unsafe_tsql_session_options() {
        blocked_tsql("SET ROWCOUNT 0");
        blocked_tsql("SET IDENTITY_INSERT dbo.t ON");
        blocked_tsql("SET IMPLICIT_TRANSACTIONS ON");
        blocked_tsql("SET ROLE db_owner");
        blocked_tsql("SET NOCOUNT");
        blocked_tsql("SET TRANSACTION READ WRITE");
        blocked_tsql("SET TRANSACTION ISOLATION LEVEL READ COMMITTED; DELETE FROM t");
        blocked_tsql("SET ANSI_NULLS ON; INSERT INTO t VALUES (1)");
    }

    #[test]
    fn blocks_tsql_writes_and_ddl() {
        blocked_tsql("INSERT INTO t VALUES (1)");
        blocked_tsql("UPDATE t SET a = 1");
        blocked_tsql("DELETE FROM t");
        blocked_tsql("MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1;");
        blocked_tsql("TRUNCATE TABLE t");
        blocked_tsql("CREATE TABLE t (id int)");
        blocked_tsql("CREATE INDEX i ON t (id)");
        blocked_tsql("ALTER TABLE t ADD c int");
        blocked_tsql("DROP TABLE t");
        blocked_tsql("GRANT SELECT ON t TO u");
        blocked_tsql("REVOKE SELECT ON t FROM u");
        blocked_tsql("USE master");
        blocked_tsql("BACKUP DATABASE x TO DISK = 'x.bak'");
        blocked_tsql("RESTORE DATABASE x FROM DISK = 'x.bak'");
        blocked_tsql("DBCC CHECKDB");
        blocked_tsql("BULK INSERT t FROM 'x.csv'");
        blocked_tsql("BEGIN TRANSACTION; SELECT 1");
    }

    #[test]
    fn tsql_bracket_identifiers_hide_comments_and_quotes() {
        // `[a--b]` is a delimited identifier, not the start of a `--` comment; the statement
        // after it is still seen and rejected.
        blocked_tsql("SELECT [a--b], 1 DELETE FROM t");
        // `[it's]` is an identifier, not an unterminated string. `]]` escapes a closing bracket.
        allowed_tsql("SELECT [it's], [a]]b] FROM t");
        allowed_tsql("SELECT [dbo].[users]]archive].[delete] FROM t");
        blocked_tsql("SELECT [unterminated FROM t");
    }

    #[test]
    fn tsql_disables_postgres_dollar_quoting() {
        // With dollar-quoting disabled the whole script is tokenized and the DELETE is seen.
        blocked_tsql("SELECT $tag$; DELETE FROM t; $tag$");
        blocked_tsql("SELECT $$; DELETE FROM t; $$");
    }

    #[test]
    fn tsql_checks_every_set_occurrence_and_new_write_keywords() {
        // T-SQL does not require semicolons, so a `SET` or a write keyword can follow another
        // statement in the same token stream.
        allowed_tsql("SELECT 1 SET NOCOUNT ON");
        allowed_tsql("SELECT 1 SET ANSI_NULLS ON");
        blocked_tsql("SELECT 1 SET IMPLICIT_TRANSACTIONS ON");
        blocked_tsql("SELECT 1 DENY SELECT ON t TO u");
        blocked_tsql("SELECT 1 WRITETEXT t.col 'x'");
        blocked_tsql("SELECT 1 UPDATETEXT t.col 0 0 'x'");
        blocked_tsql("SELECT 1 SETUSER 'sa'");
        blocked_tsql("SELECT 1 CHECKPOINT");
        blocked_tsql("SELECT NEXT VALUE FOR seq");
    }

    #[test]
    fn blocks_tsql_procedures_and_remote_sources() {
        blocked_tsql("EXEC sp_who");
        blocked_tsql("EXECUTE dbo.some_proc");
        blocked_tsql("EXEC('SELECT 1')");
        blocked_tsql("sp_who");
        blocked_tsql("xp_cmdshell 'dir'");
        blocked_tsql("SELECT * FROM sp_who");
        blocked_tsql("SELECT * FROM OPENQUERY(linked, 'SELECT 1')");
        blocked_tsql("SELECT * FROM OPENROWSET('SQLNCLI', 'x', 'SELECT 1')");
        blocked_tsql("SELECT * FROM OPENDATASOURCE('SQLNCLI', 'x').db.dbo.t");
    }

    #[test]
    fn blocks_select_into_in_both_dialects() {
        blocked("SELECT * INTO copy FROM t");
        blocked("SELECT * INTO OUTFILE '/tmp/x' FROM t");
        blocked_tsql("SELECT * INTO copy FROM t");
        blocked_tsql("SELECT * INTO #tmp FROM t");
        blocked_tsql("SELECT id INTO dbo.backup FROM t");
    }

    #[test]
    fn enforce_dialect_applies_the_requested_dialect() {
        let tsql_set = QueryRequest::new("SET NOCOUNT ON").with_read_only(true);
        assert!(enforce_dialect(&tsql_set, false, Dialect::TSql).unwrap());
        assert!(matches!(
            enforce_dialect(&tsql_set, false, Dialect::Postgres),
            Err(CoreError::ReadOnlyViolation(_))
        ));

        let select = QueryRequest::new("SELECT 1");
        assert!(!enforce_dialect(&select, false, Dialect::TSql).unwrap());
        assert!(enforce_dialect(&select, true, Dialect::TSql).unwrap());

        let write = QueryRequest::new("DELETE FROM t").with_read_only(true);
        assert!(matches!(
            enforce_dialect(&write, false, Dialect::TSql),
            Err(CoreError::ReadOnlyViolation(_))
        ));
    }

    #[test]
    fn enforce_dialect_splits_go_batches() {
        let script = QueryRequest::new("SELECT 1;\nGO\nSELECT 2").with_read_only(true);
        assert!(enforce_dialect(&script, false, Dialect::TSql).unwrap());

        let safe_go =
            QueryRequest::new("SELECT 'GO' AS marker;\nGO\nSELECT 2").with_read_only(true);
        assert!(enforce_dialect(&safe_go, false, Dialect::TSql).unwrap());

        let evil = QueryRequest::new("SELECT 1;\nGO\nDELETE FROM t").with_read_only(true);
        assert!(matches!(
            enforce_dialect(&evil, false, Dialect::TSql),
            Err(CoreError::ReadOnlyViolation(_))
        ));

        let comment_go = QueryRequest::new("-- GO\nDELETE FROM t").with_read_only(true);
        assert!(matches!(
            enforce_dialect(&comment_go, false, Dialect::TSql),
            Err(CoreError::ReadOnlyViolation(_))
        ));
    }

    #[test]
    fn split_batches_splits_on_go_lines() {
        assert_eq!(
            split_batches("SELECT 1\nGO\nSELECT 2\nGO\n"),
            vec!["SELECT 1", "SELECT 2"]
        );
        assert_eq!(split_batches("SELECT 1"), vec!["SELECT 1"]);
        assert_eq!(
            split_batches("SELECT 1\r\nGO\r\nSELECT 2"),
            vec!["SELECT 1", "SELECT 2"]
        );
        assert!(split_batches("").is_empty());
        assert!(split_batches("   \n\t\n").is_empty());
        assert!(split_batches("GO").is_empty());
        assert_eq!(split_batches("GO\nSELECT 1\nGO"), vec!["SELECT 1"]);
    }

    #[test]
    fn split_batches_accepts_go_count_and_case() {
        assert_eq!(
            split_batches("SELECT 1\nGo 5\nSELECT 2"),
            vec!["SELECT 1", "SELECT 2"]
        );
        assert_eq!(
            split_batches("SELECT 1\n  go  10  \nSELECT 2"),
            vec!["SELECT 1", "SELECT 2"]
        );
        assert_eq!(
            split_batches("SELECT 1\nGO 3 -- repeat\nSELECT 2"),
            vec!["SELECT 1", "SELECT 2"]
        );
        assert_eq!(split_batches("SELECT GO FROM t"), vec!["SELECT GO FROM t"]);
        assert_eq!(
            split_batches("SELECT 1\nGO 1 2\nSELECT 2"),
            vec!["SELECT 1\nGO 1 2\nSELECT 2"]
        );
        assert_eq!(
            split_batches("SELECT 1\nGO x\nSELECT 2"),
            vec!["SELECT 1\nGO x\nSELECT 2"]
        );
    }

    fn allowed_explain(sql: &str, mode: ExplainMode, read_only: bool, dialect: Dialect) {
        ensure_explainable(sql, mode, read_only, dialect)
            .unwrap_or_else(|err| panic!("expected `{sql}` to be explainable, got {err:?}"));
    }

    fn blocked_explain(sql: &str, mode: ExplainMode, read_only: bool, dialect: Dialect) {
        assert!(
            ensure_explainable(sql, mode, read_only, dialect).is_err(),
            "expected `{sql}` to be rejected for explain mode {mode:?}"
        );
    }

    #[test]
    fn explainable_rejects_empty_and_leading_explain() {
        blocked_explain("", ExplainMode::Estimated, false, Dialect::Postgres);
        blocked_explain("   \n\t", ExplainMode::Actual, true, Dialect::TSql);
        let err = ensure_explainable(
            "  /* lead */ explain analyze select 1",
            ExplainMode::Actual,
            false,
            Dialect::Postgres,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("Remove the leading EXPLAIN keyword; Kestrel adds it automatically.")
        );
        blocked_explain(
            "EXPLAIN SELECT 1",
            ExplainMode::Estimated,
            false,
            Dialect::TSql,
        );
        allowed_explain(
            "SELECT 'EXPLAIN' AS label",
            ExplainMode::Estimated,
            false,
            Dialect::Postgres,
        );
    }

    #[test]
    fn explainable_tsql_rejects_go_and_showplan_tokens_in_both_modes() {
        for mode in [ExplainMode::Estimated, ExplainMode::Actual] {
            blocked_explain(
                "SET SHOWPLAN_XML OFF\nGO\nDROP TABLE x",
                mode,
                false,
                Dialect::TSql,
            );
            blocked_explain("SELECT 1\nGO\nSELECT 2", mode, false, Dialect::TSql);
            blocked_explain("SELECT 1 -- GO\nGO\nSELECT 2", mode, false, Dialect::TSql);
            blocked_explain("SET SHOWPLAN_XML OFF", mode, false, Dialect::TSql);
            blocked_explain("SET SHOWPLAN_ALL ON", mode, false, Dialect::TSql);
            blocked_explain("SET SHOWPLAN_TEXT ON", mode, false, Dialect::TSql);
            blocked_explain("SET STATISTICS IO ON", mode, false, Dialect::TSql);
            allowed_explain(
                "SELECT 'GO' AS marker, [SHOWPLAN_XML], [STATISTICS] FROM t",
                mode,
                false,
                Dialect::TSql,
            );
            allowed_explain("SELECT 'x\nGO\ny' AS marker", mode, false, Dialect::TSql);
        }
    }

    #[test]
    fn explainable_tsql_writable_actual_rejects_escape_hatches() {
        blocked_explain(
            "SELECT 1; DROP TABLE x",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        blocked_explain("dbo.my_proc", ExplainMode::Actual, false, Dialect::TSql);
        blocked_explain(
            "INSERT INTO t EXEC dbo.proc",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        blocked_explain("SELECT 1 COMMIT", ExplainMode::Actual, false, Dialect::TSql);
        blocked_explain(
            "SELECT 1; COMMIT",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        blocked_explain(
            "SET XACT_ABORT ON",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        blocked_explain(
            "SET IMPLICIT_TRANSACTIONS ON",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        blocked_explain(
            "SELECT * FROM OPENQUERY(srv, 'SELECT 1')",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        blocked_explain(
            "SAVE TRANSACTION sp1",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        blocked_explain(
            "SELECT 1; EXEC dbo.proc",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
    }

    #[test]
    fn tsql_quoted_bare_procedure_calls_are_rejected() {
        for sql in [
            "[dbo].[p]",
            "\"dbo\".\"p\"",
            "[sp_rename] 'a','b'",
            "[p] @select = 1",
            "/*x*/[p]",
        ] {
            blocked_tsql(sql);
            assert!(!is_read_only_dialect(sql, Dialect::TSql), "`{sql}`");
            assert!(
                ensure_explainable(sql, ExplainMode::Actual, true, Dialect::TSql).is_err(),
                "read-only actual plan must reject `{sql}`"
            );
            assert!(
                ensure_explainable(sql, ExplainMode::Actual, false, Dialect::TSql).is_err(),
                "writable actual plan must reject `{sql}`"
            );
        }

        allowed_tsql("SELECT [commit] FROM t");
        allowed_explain(
            "SELECT [commit] FROM t",
            ExplainMode::Actual,
            true,
            Dialect::TSql,
        );
        allowed_explain(
            "SELECT [commit] FROM t",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
    }

    #[test]
    fn explainable_tsql_writable_actual_allows_fetch_next_and_blocks_next_value_for() {
        allowed_explain(
            "SELECT * FROM t ORDER BY id OFFSET 0 ROWS FETCH NEXT 10 ROWS ONLY",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        let err = ensure_explainable(
            "SELECT NEXT VALUE FOR seq",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        )
        .unwrap_err();
        assert!(err.to_string().contains("NEXT VALUE FOR"), "{err}");
        let err = ensure_explainable("SELECT 1 COMMIT", ExplainMode::Actual, false, Dialect::TSql)
            .unwrap_err();
        assert!(err.to_string().contains("COMMIT"), "{err}");
    }

    #[test]
    fn blocks_lone_carriage_return_after_line_comment() {
        blocked("SELECT 1 -- comment\rDROP TABLE x");
        blocked_tsql("SELECT 1 -- comment\rDROP TABLE x");
        allowed("SELECT 1 -- comment\r\nSELECT 2");
    }

    #[test]
    fn explainable_tsql_writable_actual_allows_quoted_and_temp_constructs() {
        allowed_explain(
            "SELECT [commit] FROM t",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        allowed_explain(
            "SELECT * FROM #temp",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        allowed_explain(
            "SELECT * INTO #temp FROM t",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        allowed_explain(
            "SELECT 'C:\\x' AS path, 'COMMIT' AS word",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        allowed_explain(
            "INSERT INTO t (a) VALUES (1); UPDATE t SET a = 2; DELETE FROM t WHERE a = 3",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        allowed_explain(
            "DECLARE @x int = 1; SELECT @x",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        allowed_explain(
            "WITH cte AS (SELECT 1 AS n) SELECT n FROM cte",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
        allowed_explain(
            "SET NOCOUNT ON; SELECT 1",
            ExplainMode::Actual,
            false,
            Dialect::TSql,
        );
    }

    #[test]
    fn explainable_actual_read_only_applies_read_only_guard() {
        allowed_explain(
            "SELECT * FROM t WHERE id = 1",
            ExplainMode::Actual,
            true,
            Dialect::TSql,
        );
        blocked_explain(
            "INSERT INTO t VALUES (1)",
            ExplainMode::Actual,
            true,
            Dialect::TSql,
        );
        blocked_explain(
            "SELECT * FROM t FOR UPDATE",
            ExplainMode::Actual,
            true,
            Dialect::Postgres,
        );
        blocked_explain(
            "SELECT * FROM #temp",
            ExplainMode::Actual,
            true,
            Dialect::TSql,
        );
        // Existing read-only path remains strict about backslashes and temp tables.
        assert!(ensure_read_only_dialect("SELECT 'C:\\temp'", Dialect::TSql).is_err());
        assert!(ensure_read_only_dialect("SELECT * FROM #temp", Dialect::TSql).is_err());
    }

    #[test]
    fn explainable_postgres_allows_estimated_writes_and_checks_actual_read_only() {
        allowed_explain(
            "INSERT INTO t VALUES (1)",
            ExplainMode::Estimated,
            false,
            Dialect::Postgres,
        );
        blocked_explain(
            "INSERT INTO t VALUES (1)",
            ExplainMode::Actual,
            true,
            Dialect::Postgres,
        );
    }

    #[test]
    fn split_batches_ignores_go_in_strings_and_comments() {
        assert_eq!(
            split_batches("SELECT 'GO' AS marker\nFROM t"),
            vec!["SELECT 'GO' AS marker\nFROM t"]
        );
        assert_eq!(
            split_batches("SELECT 'a\nGO\nb'"),
            vec!["SELECT 'a\nGO\nb'"]
        );
        assert_eq!(
            split_batches("SELECT 'it''s GO'\nFROM t"),
            vec!["SELECT 'it''s GO'\nFROM t"]
        );
        assert_eq!(
            split_batches("SELECT \"GO\" FROM t"),
            vec!["SELECT \"GO\" FROM t"]
        );
        assert_eq!(
            split_batches("SELECT 1 -- GO\nGO\nSELECT 2"),
            vec!["SELECT 1 -- GO", "SELECT 2"]
        );
        assert_eq!(
            split_batches("/*\nGO\n*/\nSELECT 1"),
            vec!["/*\nGO\n*/\nSELECT 1"]
        );
        assert_eq!(
            split_batches("/* nested /* GO */ GO */ SELECT 1\nGO\nSELECT 2"),
            vec!["/* nested /* GO */ GO */ SELECT 1", "SELECT 2"]
        );
        assert_eq!(split_batches("-- GO\nSELECT 1"), vec!["-- GO\nSELECT 1"]);
    }

    #[test]
    fn clickhouse_read_only_allows_queries_and_read_only_show() {
        for sql in [
            "SELECT 1",
            "WITH 1 AS x SELECT x",
            "SELECT * FROM `system`.`tables`",
            "SELECT * FROM \"system\".\"tables\"",
            "SELECT * FROM system.tables FORMAT JSON",
            "SELECT 1 -- ; DROP TABLE x",
            "SELECT '#not a comment' AS value",
            "SELECT $$not-a-dollar-quote$$",
            "SELECT $tag$'DROP TABLE x'$tag$ AS value",
            "SELECT $1$abc$1$ AS value",
            "SELECT $1a$'DROP TABLE x'$1a$ AS value",
            "SELECT 1 // line comment",
            "SELECT 1 # line comment",
            "SELECT replace(name, 'a', 'b') FROM t",
            "SELECT * REPLACE (name AS alias) FROM t",
            "SELECT settings FROM t",
            "SELECT settings AS x FROM t",
            "SELECT * FROM system.settings",
            "SELECT * FROM system\u{200B}.settings",
            "SELECT * FROM system.tables",
            "SELECT `a\\`b` FROM t",
            "SELECT `\\`'` FROM t",
            "SELECT `drop` FROM t",
            "SHOW TABLES",
            "SHOW CREATE TABLE analytics.events",
            "DESCRIBE TABLE analytics.events",
            "EXPLAIN SELECT 1",
        ] {
            assert!(
                ensure_read_only_dialect(sql, Dialect::ClickHouse).is_ok(),
                "`{sql}` should be read-only"
            );
        }
    }

    #[test]
    fn clickhouse_read_only_rejects_writes_and_admin_statements() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "ALTER TABLE t UPDATE x = 1",
            "ALTER TABLE t DELETE WHERE x = 1",
            "CREATE TABLE t (x UInt8) ENGINE = Memory",
            "DROP TABLE t",
            "TRUNCATE TABLE t",
            "OPTIMIZE TABLE t FINAL",
            "KILL QUERY WHERE query_id = 'x'",
            "SYSTEM RELOAD DICTIONARY x",
            "SET readonly = 0",
            "GRANT SELECT ON *.* TO u",
            "REVOKE SELECT ON *.* FROM u",
            "RENAME TABLE a TO b",
            "ATTACH TABLE t",
            "DETACH TABLE t",
            "SELECT * INTO OUTFILE '/tmp/x' FROM t",
            "SELECT $$'$$ INTO OUTFILE '/tmp/x' --'",
            "SELECT $$'$$; DROP TABLE t --'",
            "SELECT $tag$'$tag$ INTO OUTFILE '/tmp/x' --'",
            "SELECT $1$'$1$ INTO OUTFILE '/tmp/x' --'",
            "SELECT $1$'$1$; DROP TABLE t --'",
            "SELECT $123$'$123$ INTO OUTFILE '/tmp/x' --'",
            "SELECT $1a$'$1a$ INTO OUTFILE '/tmp/x' --'",
            "SELECT $a-b$'$a-b$ INTO OUTFILE '/tmp/x' --'",
            "SELECT $a-b$'DROP TABLE x'$a-b$ AS value",
            "SELECT $\n$'DROP TABLE x'$\n$ AS value",
            "SELECT `\\`'` INTO OUTFILE '/tmp/x' --'",
            "SELECT ‘x’ INTO OUTFILE '/tmp/x'",
            "SELECT “x” INTO OUTFILE '/tmp/x'",
            "--\rSELECT '\nDROP TABLE t --'",
            "SELECT 1 // comment\n; DROP TABLE t",
            "SELECT 1 SETTINGS max_result_rows = 0",
            "SELECT 1 SETTINGS\u{200B}readonly=0",
            "SELECT 1 SETTINGS\u{00A0}readonly=0",
            "SELECT 1 SETTINGS some_bool",
            "SELECT 1. SETTINGS readonly=2",
            "SELECT * FROM t SETTINGS readonly = 0",
            "SELECT * FROM t SETTINGS some_bool",
            "SELECT * FROM url('http://example.com')",
            "SELECT * FROM url\u{200B}('http://example.com')",
            "SELECT * FROM remote('host', db.t)",
            "SELECT file('/etc/passwd')",
            "SELECT file\u{FEFF}('/etc/passwd')",
            "SELECT `url`('http://example.com')",
            "SELECT * FROM system.settings SETTINGS readonly = 0",
            "SHOW CREATE TABLE t INTO OUTFILE '/tmp/x'",
            "SHOW CREATE TABLE t SETTINGS readonly = 0",
            "EXPLAIN ANALYZE SELECT 1",
            "SELECT 1 PARALLEL WITH TRUNCATE TABLE t",
            "SELECT 1 PARALLEL WITH SELECT 2",
            "SELECT 1; DROP TABLE t",
            "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x",
        ] {
            assert!(
                ensure_read_only_dialect(sql, Dialect::ClickHouse).is_err(),
                "`{sql}` must be rejected"
            );
        }
    }

    #[test]
    fn clickhouse_read_only_rejects_ambiguous_lexical_regions() {
        for sql in [
            "SELECT 'unterminated",
            "SELECT $$unterminated",
            "SELECT $tag$unterminated",
            "SELECT $1$unterminated",
            "SELECT $a-b$unterminated",
            "SELECT $a-b$closed$a-b$",
            "SELECT $\n$closed$\n$",
            "SELECT * FROM `unterminated",
            "SELECT 1 /* unterminated",
            "SELECT 1 /* outer /* inner */ */",
            "SELECT `drop` FROM t; DELETE FROM t",
        ] {
            assert!(
                ensure_read_only_dialect(sql, Dialect::ClickHouse).is_err(),
                "`{sql}` must be rejected"
            );
        }
    }
}
