//! SQL discovery, probe, explain, activity and proposal tools.

use std::sync::Arc;
use std::time::Duration;

use kestrel_core::{
    AgentEvent, ApprovalDecision, ApprovalKind, ApprovalPreview, CellValue, CoreError, Dialect,
    ExplainMode, ExplainRequest, QueryRequest, ScopedConnection, SqlProposal, SqlVerification,
    TableRef, TabularResult,
};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::policy;
use crate::render;
use crate::tools::{
    ToolError, ToolOutput, ToolRunState, optional_string, optional_u64, required_string,
    resolve_sql, shorten, string_array,
};

const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_MAX_ROWS: usize = 20;
const SEARCH_MAX_ROWS: usize = 200;
const ACTIVITY_MAX_ROWS: usize = 50;
const LIST_TABLES_DEFAULT_LIMIT: usize = 100;
const LIST_TABLES_MAX_LIMIT: usize = 200;
const WILDCARD_SEARCH_LIMIT: usize = 100;

fn cell_to_string(cell: &CellValue) -> String {
    match cell {
        CellValue::Null => "NULL".to_string(),
        CellValue::Bytes(bytes) => format!("<{} bytes>", bytes.len()),
        other => other.to_string(),
    }
}

fn effective_database(
    scoped: &ScopedConnection,
    override_database: Option<&str>,
) -> Option<String> {
    override_database
        .map(str::trim)
        .filter(|database| !database.is_empty())
        .map(str::to_string)
        .or_else(|| {
            scoped
                .database
                .as_deref()
                .map(str::trim)
                .filter(|database| !database.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            scoped
                .profile
                .database
                .as_deref()
                .map(str::trim)
                .filter(|database| !database.is_empty())
                .map(str::to_string)
        })
}

pub(crate) async fn list_databases(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let (scoped, _dialect) = resolve_sql(args, state)?;
    let database = optional_string(args, "database")?;
    let provider = state
        .sessions
        .sql_for(&scoped, database.as_deref())
        .await
        .map_err(|err| tool_core_error(err, cancel))?;
    let databases = provider
        .list_databases()
        .await
        .map_err(|err| tool_core_error(err, cancel))?;
    let body = if databases.is_empty() {
        "(no databases)".to_string()
    } else {
        databases.join("\n")
    };
    Ok(ToolOutput::text(
        format!("Databases on {}", scoped.alias),
        body,
        Some(scoped.profile.id),
    ))
}

fn render_table_list(tables: Vec<TableRef>, limit: usize) -> (String, bool) {
    let mut sorted = tables;
    sorted.sort_by(|left, right| {
        left.schema
            .as_deref()
            .unwrap_or("")
            .cmp(right.schema.as_deref().unwrap_or(""))
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.kind.cmp(&right.kind))
    });
    let total = sorted.len();
    let truncated = total > limit;
    let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
    for table in sorted.into_iter().take(limit) {
        let schema = table
            .schema
            .as_deref()
            .map(str::trim)
            .filter(|schema| !schema.is_empty())
            .unwrap_or("(default)")
            .to_string();
        let entry = format!("{} ({})", table.name, table.kind);
        match grouped.last_mut() {
            Some((last_schema, entries)) if last_schema == &schema => entries.push(entry),
            _ => grouped.push((schema, vec![entry])),
        }
    }
    if grouped.is_empty() {
        return ("(no tables or views found)".to_string(), false);
    }
    let mut body = String::new();
    for (index, (schema, entries)) in grouped.iter().enumerate() {
        if index > 0 {
            body.push('\n');
        }
        body.push_str(&format!("schema {schema}:\n"));
        for entry in entries {
            body.push_str("  ");
            body.push_str(entry);
            body.push('\n');
        }
    }
    while body.ends_with('\n') {
        body.pop();
    }
    if truncated {
        body.push_str(&format!(
            "\n… {} more tables/views omitted (showing {limit} of {total})",
            total - limit
        ));
    }
    (body, truncated)
}

fn wildcard_only_terms(terms: &[String]) -> bool {
    terms.is_empty()
        || terms.iter().all(|term| {
            let trimmed = term.trim();
            trimmed.is_empty() || trimmed.chars().all(|ch| ch == '*' || ch == '%')
        })
}

pub(crate) async fn list_tables(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let (scoped, _dialect) = resolve_sql(args, state)?;
    let database = optional_string(args, "database")?;
    let schema = optional_string(args, "schema")?;
    let limit = optional_u64(args, "limit")?
        .unwrap_or(LIST_TABLES_DEFAULT_LIMIT as u64)
        .clamp(1, LIST_TABLES_MAX_LIMIT as u64) as usize;
    let provider = state
        .sessions
        .sql_for(&scoped, database.as_deref())
        .await
        .map_err(|err| tool_core_error(err, cancel))?;
    let tables = provider
        .list_tables(schema.as_deref())
        .await
        .map_err(|err| tool_core_error(err, cancel))?;
    let (body, truncated) = render_table_list(tables, limit);
    let title = match schema.as_deref() {
        Some(schema) => format!(
            "Tables in schema {} on {}",
            shorten(schema, 60),
            scoped.alias
        ),
        None => format!("Tables on {}", scoped.alias),
    };
    Ok(ToolOutput {
        title,
        body,
        truncated,
        connection: Some(scoped.profile.id),
        proposal: None,
    })
}

/// `schema.name`, or just `name` for engines without schemas such as MySQL.
fn qualified_name(schema: &str, name: &str) -> String {
    if schema.is_empty() {
        name.to_string()
    } else {
        format!("{schema}.{name}")
    }
}

fn escape_like_literal(term: &str, dialect: Dialect) -> String {
    if dialect == Dialect::ClickHouse {
        // ClickHouse has no LIKE ... ESCAPE clause; the caller uses a literal substring search
        // (`positionCaseInsensitive`) instead, so only string-literal escaping is needed here.
        let mut escaped = String::new();
        for ch in term.to_lowercase().chars() {
            match ch {
                '\\' => escaped.push_str("\\\\"),
                '\'' => escaped.push_str("''"),
                other => escaped.push(other),
            }
        }
        return escaped;
    }
    let mut escaped = String::new();
    for ch in term.to_lowercase().chars() {
        match ch {
            '!' => escaped.push_str("!!"),
            '%' => escaped.push_str("!%"),
            '_' => escaped.push_str("!_"),
            '[' if dialect == Dialect::TSql => escaped.push_str("!["),
            '\'' => escaped.push_str("''"),
            // Whether a backslash escapes depends on the SQL mode, so match any character instead.
            '\\' if dialect == Dialect::MySql => escaped.push('_'),
            other => escaped.push(other),
        }
    }
    escaped
}

fn column_search_sql(dialect: Dialect, terms: &[String]) -> String {
    let conditions = terms
        .iter()
        .map(|term| {
            let literal = escape_like_literal(term, dialect);
            match dialect {
                Dialect::Postgres | Dialect::MySql => format!(
                    "(lower(table_name) LIKE '%{literal}%' ESCAPE '!' OR \
                     lower(column_name) LIKE '%{literal}%' ESCAPE '!')"
                ),
                Dialect::TSql => format!(
                    "(LOWER(TABLE_NAME) LIKE N'%{literal}%' ESCAPE '!' OR \
                     LOWER(COLUMN_NAME) LIKE N'%{literal}%' ESCAPE '!')"
                ),
                Dialect::ClickHouse => format!(
                    "(positionCaseInsensitive(table, '{literal}') > 0 OR \
                     positionCaseInsensitive(name, '{literal}') > 0)"
                ),
            }
        })
        .collect::<Vec<_>>()
        .join(" OR ");
    match dialect {
        Dialect::Postgres => format!(
            "SELECT table_schema, table_name, column_name, data_type \
             FROM information_schema.columns \
             WHERE lower(table_schema) NOT IN ('pg_catalog', 'information_schema', 'sys') \
             AND ({conditions}) \
             ORDER BY table_schema, table_name, ordinal_position LIMIT 200"
        ),
        Dialect::MySql => format!(
            "SELECT '' AS table_schema, table_name, column_name, data_type \
             FROM information_schema.columns \
             WHERE table_schema = DATABASE() \
             AND ({conditions}) \
             ORDER BY table_name, ordinal_position LIMIT 200"
        ),
        Dialect::TSql => format!(
            "SELECT TOP (200) TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, DATA_TYPE \
             FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE LOWER(TABLE_SCHEMA) NOT IN (N'pg_catalog', N'information_schema', N'sys') \
             AND ({conditions}) \
             ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION"
        ),
        Dialect::ClickHouse => format!(
            "SELECT database AS table_schema, table AS table_name, name AS column_name, \
             type AS data_type \
             FROM system.columns \
             WHERE database = currentDatabase() \
             AND ({conditions}) \
             ORDER BY table, position LIMIT 200"
        ),
    }
}

pub(crate) async fn search_schema(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let (scoped, dialect) = resolve_sql(args, state)?;
    let terms = string_array(args, "terms", true)?;
    let database = optional_string(args, "database")?;
    let provider = state
        .sessions
        .sql_for(&scoped, database.as_deref())
        .await
        .map_err(|err| tool_core_error(err, cancel))?;

    if wildcard_only_terms(&terms) {
        let tables = provider
            .list_tables(None)
            .await
            .map_err(|err| tool_core_error(err, cancel))?;
        let (body, truncated) = render_table_list(tables, WILDCARD_SEARCH_LIMIT);
        return Ok(ToolOutput {
            title: format!("Schema search on {}: all tables", scoped.alias),
            body,
            truncated,
            connection: Some(scoped.profile.id),
            proposal: None,
        });
    }

    let tables = provider
        .list_tables(None)
        .await
        .map_err(|err| tool_core_error(err, cancel))?;
    let lower_terms = terms
        .iter()
        .map(|term| term.to_lowercase())
        .collect::<Vec<_>>();
    let mut matching_tables = Vec::new();
    for table in tables {
        let name_lower = table.name.to_lowercase();
        let full_lower = format!(
            "{}.{}",
            table.schema.as_deref().unwrap_or_default(),
            table.name
        )
        .to_lowercase();
        if lower_terms
            .iter()
            .any(|term| name_lower.contains(term) || full_lower.contains(term))
        {
            matching_tables.push(format!(
                "{} ({})",
                qualified_name(table.schema.as_deref().unwrap_or(""), &table.name),
                table.kind
            ));
        }
    }
    matching_tables.sort();
    let table_total = matching_tables.len();
    matching_tables.truncate(40);

    let query = column_search_sql(dialect, &terms);
    let request = QueryRequest::new(query)
        .with_read_only(true)
        .with_max_rows(SEARCH_MAX_ROWS)
        .with_timeout(QUERY_TIMEOUT)
        .with_cancel(cancel.clone());
    let columns_result = provider.execute(request).await;

    let mut sections = Vec::new();
    if !matching_tables.is_empty() {
        let mut section = format!("matching tables:\n{}", matching_tables.join("\n"));
        if table_total > matching_tables.len() {
            section.push_str(&format!(
                "\n… {} more matching tables omitted",
                table_total - matching_tables.len()
            ));
        }
        sections.push(section);
    }

    match columns_result {
        Ok(result) => {
            let mut lines = Vec::new();
            let total = result.rows.len();
            for row in result.rows.iter().take(80) {
                let table_schema = row
                    .first()
                    .map(cell_to_string)
                    .unwrap_or_else(|| "?".to_string());
                let table_name = row
                    .get(1)
                    .map(cell_to_string)
                    .unwrap_or_else(|| "?".to_string());
                let column_name = row
                    .get(2)
                    .map(cell_to_string)
                    .unwrap_or_else(|| "?".to_string());
                let data_type = row
                    .get(3)
                    .map(cell_to_string)
                    .unwrap_or_else(|| "?".to_string());
                lines.push(format!(
                    "{}.{column_name} {data_type}",
                    qualified_name(&table_schema, &table_name)
                ));
            }
            if !lines.is_empty() {
                let mut section = format!("matching columns:\n{}", lines.join("\n"));
                if total > lines.len() {
                    section.push_str(&format!(
                        "\n… {} more matching columns omitted",
                        total - lines.len()
                    ));
                }
                sections.push(section);
            }
        }
        Err(err) => {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if matches!(&err, CoreError::Cancelled) {
                return Err(tool_core_error(err, cancel));
            }
            sections.push(format!(
                "column catalog search failed: {}",
                crate::tools::safe_core_error_message(&err)
            ));
        }
    }

    if sections.is_empty() {
        sections.push(format!(
            "no tables or columns matched terms: {}",
            terms.join(", ")
        ));
    }
    let body = sections.join("\n\n");
    Ok(ToolOutput::text(
        format!(
            "Schema search on {}: {}",
            scoped.alias,
            shorten(&terms.join(", "), 80)
        ),
        body,
        Some(scoped.profile.id),
    ))
}

pub(crate) async fn describe(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let (scoped, _dialect) = resolve_sql(args, state)?;
    let objects = string_array(args, "objects", true)?;
    if objects.is_empty() {
        return Err(ToolError::Failed(
            "argument `objects` must contain at least one object name".to_string(),
        ));
    }
    if objects.len() > 5 {
        return Err(ToolError::Failed(
            "sql_describe accepts at most 5 objects per call; make multiple calls instead"
                .to_string(),
        ));
    }
    let database = optional_string(args, "database")?;
    let provider = state
        .sessions
        .sql_for(&scoped, database.as_deref())
        .await
        .map_err(|err| tool_core_error(err, cancel))?;

    let mut sections = Vec::new();
    let mut failures = 0usize;
    for object in &objects {
        match provider.describe_object(object).await {
            Ok(details) => sections.push(render::render_object_details(&details)),
            Err(err) => {
                if cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                failures += 1;
                sections.push(format!(
                    "{object}: error: {}",
                    crate::tools::safe_core_error_message(&err)
                ));
            }
        }
    }
    if failures == objects.len() {
        return Err(ToolError::Failed(sections.join("\n\n")));
    }
    Ok(ToolOutput::text(
        format!(
            "Describe on {}: {}",
            scoped.alias,
            shorten(&objects.join(", "), 100)
        ),
        sections.join("\n\n"),
        Some(scoped.profile.id),
    ))
}

pub(crate) async fn probe(
    args: &Value,
    call_id: &str,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let (scoped, dialect) = resolve_sql(args, state)?;
    let sql = required_string(args, "sql")?;
    let purpose = required_string(args, "purpose")?;
    let database = optional_string(args, "database")?;

    let needs_prod_approval = policy::requires_prod_approval(state.scope.environment)
        && !state.policy.approved_prod_probes;
    let approval_wait = needs_prod_approval.then(|| state.approval_wait.begin());
    policy::validate_probe_sql(&sql, dialect)
        .map_err(|err| ToolError::Failed(format!("SQL probe rejected: {err}")))?;
    policy::ensure_row_values_allowed(&state.policy, "sql_probe").map_err(ToolError::Failed)?;

    let target_database = effective_database(&scoped, database.as_deref());
    if needs_prod_approval {
        let approval_key = (scoped.profile.id, target_database.clone());
        let already_approved = state
            .conversation_approvals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(&approval_key);
        if !already_approved {
            let _serial = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ToolError::Cancelled),
                guard = state.approval_serial.lock() => guard,
            };
            let already_approved = state.policy.approved_prod_probes
                || state
                    .conversation_approvals
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .contains(&approval_key);
            if !already_approved {
                let preview = ApprovalPreview {
                    kind: ApprovalKind::ProdSqlProbe,
                    title: format!("Run SQL probe on Prod connection `{}`", scoped.profile.name),
                    detail: format!(
                        "Environment: {}\nConnection: {} ({})\nDatabase: {}\nPurpose: {}\nThe \
                         agent will execute the SQL below read-only and send the resulting rows \
                         to the AI model.",
                        state.scope.environment.label(),
                        scoped.alias,
                        scoped.profile.name,
                        target_database.as_deref().unwrap_or("(default)"),
                        purpose
                    ),
                    sql: Some(sql.clone()),
                    connection_name: scoped.profile.name.clone(),
                    environment: state.scope.environment,
                };
                let (reply_tx, reply_rx) = oneshot::channel();
                if state
                    .events
                    .send(AgentEvent::ApprovalRequired {
                        call_id: call_id.to_string(),
                        preview,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    return Err(ToolError::Failed(
                        "approval request could not be delivered (no UI listener)".to_string(),
                    ));
                }
                let decision = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(ToolError::Cancelled),
                    result = reply_rx => match result {
                        Ok(decision) => decision,
                        Err(_) => {
                            return Err(ToolError::Failed(
                                "approval request was dismissed without a decision".to_string(),
                            ));
                        }
                    },
                };
                match decision {
                    ApprovalDecision::Once => {}
                    ApprovalDecision::ThisConversation => {
                        state
                            .conversation_approvals
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(approval_key);
                    }
                    ApprovalDecision::Deny => {
                        return Err(ToolError::Failed(format!(
                            "the user denied approval to run sql_probe on Prod connection `{}`",
                            scoped.profile.name
                        )));
                    }
                }
            }
        }
    }
    drop(approval_wait);

    let provider = state
        .sessions
        .sql_for(&scoped, database.as_deref())
        .await
        .map_err(|err| tool_core_error(err, cancel))?;
    let request = QueryRequest::new(sql)
        .with_read_only(true)
        .with_max_rows(PROBE_MAX_ROWS)
        .with_timeout(QUERY_TIMEOUT)
        .with_cancel(cancel.clone());
    let result = provider
        .execute(request)
        .await
        .map_err(|err| tool_core_error(err, cancel))?;
    let (body, truncated) = render::render_tabular(&result, state.limits.max_tool_result_bytes);
    Ok(ToolOutput {
        title: format!("SQL probe on {}: {}", scoped.alias, shorten(&purpose, 80)),
        body,
        truncated,
        connection: Some(scoped.profile.id),
        proposal: None,
    })
}

pub(crate) async fn explain(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let (scoped, dialect) = resolve_sql(args, state)?;
    let sql = required_string(args, "sql")?;
    let database = optional_string(args, "database")?;
    policy::validate_probe_sql(&sql, dialect)
        .map_err(|err| ToolError::Failed(format!("SQL explain rejected: {err}")))?;
    let provider = state
        .sessions
        .sql_for(&scoped, database.as_deref())
        .await
        .map_err(|err| tool_core_error(err, cancel))?;
    let request = ExplainRequest::new(sql, ExplainMode::Estimated)
        .with_read_only(true)
        .with_timeout(QUERY_TIMEOUT)
        .with_cancel(cancel.clone());
    let plan = provider
        .explain(request)
        .await
        .map_err(|err| tool_core_error(err, cancel))?;
    Ok(ToolOutput::text(
        format!("Estimated plan on {}", scoped.alias),
        render::render_plan(&plan),
        Some(scoped.profile.id),
    ))
}

fn safe_activity_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Postgres => {
            "SELECT pid, state, wait_event_type, wait_event, \
             now() - query_start AS query_age, pg_blocking_pids(pid) AS blocking_pids \
             FROM pg_stat_activity \
             WHERE pid <> pg_backend_pid() \
             ORDER BY query_start NULLS LAST \
             LIMIT 50"
        }
        Dialect::TSql => {
            "SELECT TOP (50) r.session_id, s.status, r.status AS request_status, \
             r.wait_type, r.wait_time, r.blocking_session_id, r.start_time \
             FROM sys.dm_exec_requests AS r \
             JOIN sys.dm_exec_sessions AS s ON s.session_id = r.session_id \
             WHERE r.session_id <> @@SPID \
             ORDER BY r.start_time"
        }
        Dialect::MySql => {
            "SELECT id AS session_id, command AS status, state, time AS query_age \
             FROM information_schema.processlist \
             WHERE id <> CONNECTION_ID() AND command NOT IN ('Sleep', 'Daemon') \
             ORDER BY time DESC \
             LIMIT 50"
        }
        Dialect::ClickHouse => {
            "SELECT query_id AS session_id, elapsed AS query_age, read_rows, read_bytes, \
             memory_usage \
             FROM system.processes \
             WHERE query <> '' \
             ORDER BY elapsed DESC \
             LIMIT 50"
        }
    }
}

fn activity_sql(dialect: Dialect, include_query_text: bool) -> &'static str {
    if !include_query_text {
        return safe_activity_sql(dialect);
    }
    match dialect {
        Dialect::Postgres => {
            "SELECT pid, usename, application_name, state, wait_event_type, wait_event, \
             now() - query_start AS query_age, pg_blocking_pids(pid) AS blocking_pids, \
             left(query, 300) AS query_text \
             FROM pg_stat_activity \
             WHERE pid <> pg_backend_pid() \
             ORDER BY query_start NULLS LAST \
             LIMIT 50"
        }
        Dialect::TSql => {
            "SELECT TOP (50) r.session_id, s.login_name, s.status, r.status AS request_status, \
             r.wait_type, r.wait_time, r.blocking_session_id, r.start_time, r.command, \
             LEFT(t.text, 300) AS query_text \
             FROM sys.dm_exec_requests AS r \
             JOIN sys.dm_exec_sessions AS s ON s.session_id = r.session_id \
             OUTER APPLY sys.dm_exec_sql_text(r.sql_handle) AS t \
             WHERE r.session_id <> @@SPID \
             ORDER BY r.start_time"
        }
        Dialect::MySql => {
            "SELECT id AS session_id, user AS login_name, db AS database_name, \
             command AS status, state, time AS query_age, LEFT(info, 300) AS query_text \
             FROM information_schema.processlist \
             WHERE id <> CONNECTION_ID() AND command NOT IN ('Sleep', 'Daemon') \
             ORDER BY time DESC \
             LIMIT 50"
        }
        Dialect::ClickHouse => {
            "SELECT query_id AS session_id, user AS login_name, elapsed AS query_age, \
             read_rows, read_bytes, memory_usage, substring(query, 1, 300) AS query_text \
             FROM system.processes \
             WHERE query <> '' \
             ORDER BY elapsed DESC \
             LIMIT 50"
        }
    }
}

fn prod_probe_approved(
    state: &ToolRunState,
    scoped: &ScopedConnection,
    database: Option<&str>,
) -> bool {
    if state.policy.approved_prod_probes {
        return true;
    }
    let key = (scoped.profile.id, effective_database(scoped, database));
    state
        .conversation_approvals
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&key)
}

const SAFE_ACTIVITY_COLUMNS: &[&str] = &[
    "pid",
    "session_id",
    "state",
    "status",
    "request_status",
    "wait_event_type",
    "wait_event",
    "wait_type",
    "wait_time",
    "blocking_pids",
    "blocking_session_id",
    "query_age",
    "start_time",
];

fn filter_safe_activity_result(result: TabularResult) -> TabularResult {
    let keep = result
        .columns
        .iter()
        .map(|column| SAFE_ACTIVITY_COLUMNS.contains(&column.name.to_ascii_lowercase().as_str()))
        .collect::<Vec<_>>();
    let columns = result
        .columns
        .into_iter()
        .enumerate()
        .filter_map(|(index, column)| keep[index].then_some(column))
        .collect::<Vec<_>>();
    let rows = result
        .rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .enumerate()
                .filter_map(|(index, cell)| {
                    keep.get(index).copied().unwrap_or(false).then_some(cell)
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let mut filtered = TabularResult::new(columns, rows);
    filtered.truncated = result.truncated;
    filtered
}

pub(crate) async fn activity(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let (scoped, dialect) = resolve_sql(args, state)?;
    let database = optional_string(args, "database")?;
    let hide_details = state.policy.never_send_row_values
        || (policy::requires_prod_approval(state.scope.environment)
            && !prod_probe_approved(state, &scoped, database.as_deref()));
    let provider = state
        .sessions
        .sql_for(&scoped, database.as_deref())
        .await
        .map_err(|err| tool_core_error(err, cancel))?;
    let request = QueryRequest::new(activity_sql(dialect, !hide_details))
        .with_read_only(true)
        .with_max_rows(ACTIVITY_MAX_ROWS)
        .with_timeout(QUERY_TIMEOUT)
        .with_cancel(cancel.clone());
    let result = provider
        .execute(request)
        .await
        .map_err(|err| tool_core_error(err, cancel))?;
    let result = if hide_details {
        filter_safe_activity_result(result)
    } else {
        result
    };
    let (body, truncated) = render::render_tabular(&result, state.limits.max_tool_result_bytes);
    Ok(ToolOutput {
        title: format!("SQL activity on {}", scoped.alias),
        body,
        truncated,
        connection: Some(scoped.profile.id),
        proposal: None,
    })
}

pub(crate) async fn propose(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let (scoped, dialect) = resolve_sql(args, state)?;
    let sql = required_string(args, "sql")?;
    let explanation = optional_string(args, "explanation")?.unwrap_or_default();
    let database = optional_string(args, "database")?;
    policy::validate_single_statement(&sql, dialect)
        .map_err(|err| ToolError::Failed(format!("SQL proposal rejected: {err}")))?;

    let provider = state
        .sessions
        .sql_for(&scoped, database.as_deref())
        .await
        .map_err(|err| tool_core_error(err, cancel))?;
    let request = ExplainRequest::new(sql.clone(), ExplainMode::Estimated)
        .with_read_only(true)
        .with_timeout(QUERY_TIMEOUT)
        .with_cancel(cancel.clone());
    let verification = match provider.explain(request).await {
        Ok(_) => SqlVerification::Verified,
        Err(err) => {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let message = crate::tools::safe_core_error_message(&err);
            if matches!(&err, CoreError::Cancelled) {
                let _ = message;
                return Err(tool_core_error(err, cancel));
            }
            if policy::is_permission_denied_error(&message) {
                SqlVerification::Unverified(format!(
                    "plan verification was denied by the database: {message}"
                ))
            } else if matches!(&err, CoreError::Unsupported(_)) {
                SqlVerification::Unverified(format!(
                    "plan verification is not supported by this provider: {message}"
                ))
            } else {
                return Err(ToolError::Failed(format!(
                    "SQL verification failed: {message}"
                )));
            }
        }
    };

    let proposal = SqlProposal {
        connection: scoped.profile.id,
        database: effective_database(&scoped, database.as_deref()),
        dialect,
        sql,
        explanation,
        verification: verification.clone(),
    };
    let _ = state.events.send(AgentEvent::SqlProposed(proposal.clone()));
    let body = match &verification {
        SqlVerification::Verified => {
            "SQL proposal accepted; estimated execution plan verification succeeded.".to_string()
        }
        SqlVerification::Unverified(reason) => {
            format!("SQL proposal accepted without execution-plan verification: {reason}")
        }
    };
    Ok(ToolOutput {
        title: format!("SQL proposal on {}", scoped.alias),
        body,
        truncated: false,
        connection: Some(scoped.profile.id),
        proposal: Some(proposal),
    })
}

fn tool_core_error(err: CoreError, cancel: &CancellationToken) -> ToolError {
    ToolError::from_core(err, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::ensure_read_only_dialect;

    #[test]
    fn wildcard_only_search_terms_are_recognized() {
        assert!(wildcard_only_terms(&[]));
        assert!(wildcard_only_terms(&["%".to_string()]));
        assert!(wildcard_only_terms(&["*".to_string(), "%%".to_string()]));
        assert!(wildcard_only_terms(&["".to_string()]));
        assert!(!wildcard_only_terms(&["players".to_string()]));
        assert!(!wildcard_only_terms(&["player%".to_string()]));
    }

    #[test]
    fn column_search_sql_is_read_only_and_escapes_like_wildcards() {
        let terms = vec!["Player_Name%!".to_string(), "a[b]".to_string()];
        for dialect in [Dialect::Postgres, Dialect::TSql, Dialect::MySql] {
            let sql = column_search_sql(dialect, &terms);
            ensure_read_only_dialect(&sql, dialect)
                .unwrap_or_else(|err| panic!("{dialect:?} search SQL rejected: {err}\n{sql}"));
            assert!(sql.contains("ESCAPE '!'"), "{sql}");
            assert!(!sql.contains("ESCAPE '\\'"), "{sql}");
            assert!(sql.contains("!_"), "{sql}");
            assert!(sql.contains("!%"), "{sql}");
            assert!(sql.contains("!!"), "{sql}");
        }
        let clickhouse = column_search_sql(Dialect::ClickHouse, &terms);
        ensure_read_only_dialect(&clickhouse, Dialect::ClickHouse).unwrap();
        assert!(clickhouse.contains("system.columns"), "{clickhouse}");
        assert!(clickhouse.contains("currentDatabase()"), "{clickhouse}");
        assert!(clickhouse.contains("LIMIT 200"), "{clickhouse}");
        assert!(
            clickhouse.contains("positionCaseInsensitive(table, 'player_name%!') > 0"),
            "{clickhouse}"
        );
        assert!(!clickhouse.contains("ESCAPE"), "{clickhouse}");
        let postgres = column_search_sql(Dialect::Postgres, &terms);
        assert!(
            postgres.contains("information_schema.columns"),
            "{postgres}"
        );
        assert!(postgres.contains("LIMIT 200"), "{postgres}");
        assert!(postgres.contains("a[b]"), "{postgres}");
        assert!(!postgres.contains("![b]"), "{postgres}");
        let tsql = column_search_sql(Dialect::TSql, &terms);
        assert!(tsql.contains("INFORMATION_SCHEMA.COLUMNS"), "{tsql}");
        assert!(tsql.contains("TABLE_SCHEMA"), "{tsql}");
        assert!(tsql.contains("TABLE_NAME"), "{tsql}");
        assert!(tsql.contains("COLUMN_NAME"), "{tsql}");
        assert!(tsql.contains("DATA_TYPE"), "{tsql}");
        assert!(tsql.contains("N'%"), "{tsql}");
        assert!(tsql.contains("a![b]"), "{tsql}");

        let hostile = ["\\' OR 1=1 -- ".to_string()];
        let mysql = column_search_sql(Dialect::MySql, &hostile);
        ensure_read_only_dialect(&mysql, Dialect::MySql).unwrap();
        assert!(!mysql.contains('\\'), "{mysql}");
        assert!(mysql.contains("'%_'' or 1=1 -- %'"), "{mysql}");

        let clickhouse = column_search_sql(Dialect::ClickHouse, &hostile);
        ensure_read_only_dialect(&clickhouse, Dialect::ClickHouse).unwrap();
        assert!(!clickhouse.contains("ESCAPE"), "{clickhouse}");
        assert!(
            clickhouse.contains(r"positionCaseInsensitive(table, '\\'' or 1=1 -- ')"),
            "{clickhouse}"
        );
    }

    #[test]
    fn mysql_activity_is_read_only_and_hides_users_and_query_text() {
        for include_query_text in [false, true] {
            ensure_read_only_dialect(
                activity_sql(Dialect::MySql, include_query_text),
                Dialect::MySql,
            )
            .unwrap();
        }
        let safe = safe_activity_sql(Dialect::MySql);
        assert!(!safe.contains("info,") && !safe.contains("user"), "{safe}");
    }

    #[test]
    fn clickhouse_activity_is_read_only_and_hides_users_and_query_text() {
        for include_query_text in [false, true] {
            ensure_read_only_dialect(
                activity_sql(Dialect::ClickHouse, include_query_text),
                Dialect::ClickHouse,
            )
            .unwrap();
        }
        let safe = safe_activity_sql(Dialect::ClickHouse);
        assert!(safe.contains("system.processes"), "{safe}");
        assert!(!safe.contains("query_start_time"), "{safe}");
        assert!(
            !safe.contains("user AS") && !safe.contains("query_text"),
            "{safe}"
        );
        let detailed = activity_sql(Dialect::ClickHouse, true);
        assert!(detailed.contains("system.processes"), "{detailed}");
        assert!(!detailed.contains("query_start_time"), "{detailed}");
    }
}
