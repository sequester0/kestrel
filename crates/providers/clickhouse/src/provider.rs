//! ClickHouse HTTP provider implementation.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use kestrel_core::clickhouse_lex::{ClickHouseSpanKind, scan_clickhouse_span};
use kestrel_core::{
    AuthMethod, CancellationToken, CellValue, ColumnMeta, ConnectionProfile, ConnectionProvider,
    CoreError, CoreResult, Dialect, ObjectColumn, ObjectDetails, ProviderFactory, QueryRequest,
    SecretStore, ServiceKind, SqlProvider, TableRef, TabularResult, parse_object_name,
    select_preview_dialect, sql_guard,
};
use kestrel_provider_http::{map_reqwest_error, reqwest};
use uuid::Uuid;

use crate::config::ClickHouseConfig;
use crate::decode::{cell_text, decode_json_compact, type_is_nullable};
use crate::metadata;

/// Default number of rows returned for a query when the caller does not specify a limit.
pub const DEFAULT_MAX_ROWS: usize = 5_000;
/// Hard upper bound accepted for [`QueryRequest::max_rows`].
pub const MAX_ROWS_LIMIT: usize = 100_000;

const TEST_TIMEOUT: Duration = Duration::from_secs(15);
const METADATA_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_BODY_CHARS: usize = 240;
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const KILL_QUERY_TIMEOUT: Duration = Duration::from_secs(3);

const PROFILE_MODE_UNKNOWN: u8 = 0;
const PROFILE_MODE_STANDARD: u8 = 1;
const PROFILE_MODE_READONLY_ONE: u8 = 2;
const PROFILE_MODE_READONLY_TWO: u8 = 3;

/// ClickHouse connection backed by its HTTP interface.
pub struct ClickHouseProvider {
    id: Uuid,
    read_only: bool,
    config: Arc<ClickHouseConfig>,
    client: reqwest::Client,
    closed: AtomicBool,
    shutdown: CancellationToken,
    profile_mode: AtomicU8,
}

impl ClickHouseProvider {
    /// Builds a provider from an already resolved configuration.
    pub fn open(id: Uuid, read_only: bool, config: ClickHouseConfig) -> CoreResult<Self> {
        let client = config.build_client()?;
        Ok(Self {
            id,
            read_only,
            config: Arc::new(config),
            client,
            closed: AtomicBool::new(false),
            shutdown: CancellationToken::new(),
            profile_mode: AtomicU8::new(PROFILE_MODE_UNKNOWN),
        })
    }

    fn ensure_open(&self) -> CoreResult<()> {
        if self.closed.load(Ordering::Acquire) {
            Err(CoreError::Connection("connection is closed".to_string()))
        } else {
            Ok(())
        }
    }

    async fn query_rows(
        &self,
        sql: &str,
        params: &[(&str, &str)],
        max_rows: usize,
        timeout: Duration,
    ) -> CoreResult<TabularResult> {
        self.ensure_open()?;
        let query_id = Uuid::new_v4().to_string();
        let response = self
            .send(QuerySpec {
                sql,
                params,
                read_only: true,
                max_rows,
                query_id: Some(&query_id),
                timeout: Some(timeout),
                cancel: None,
            })
            .await?;
        if response.body.trim().is_empty() {
            return Ok(TabularResult::empty());
        }
        let decoded = decode_json_compact(&response.body, max_rows)?;
        let mut result = TabularResult::new(decoded.columns, decoded.rows);
        result.truncated = decoded.truncated;
        Ok(result)
    }

    fn query_parameters(&self, spec: &QuerySpec<'_>, mode: u8) -> Vec<(String, String)> {
        let reduced = mode == PROFILE_MODE_READONLY_ONE;
        let mut query: Vec<(String, String)> = vec![
            ("database".to_string(), self.config.database.clone()),
            ("default_format".to_string(), "JSONCompact".to_string()),
        ];
        if !reduced {
            query.extend([
                (
                    "http_write_exception_in_output_format".to_string(),
                    "1".to_string(),
                ),
                (
                    "output_format_json_quote_64bit_integers".to_string(),
                    "1".to_string(),
                ),
                (
                    "cancel_http_readonly_queries_on_client_close".to_string(),
                    "1".to_string(),
                ),
                (
                    "max_result_rows".to_string(),
                    spec.max_rows.saturating_add(1).to_string(),
                ),
                ("result_overflow_mode".to_string(), "break".to_string()),
                (
                    "output_format_json_quote_decimals".to_string(),
                    "1".to_string(),
                ),
                (
                    "output_format_json_quote_denormals".to_string(),
                    "1".to_string(),
                ),
            ]);
        }
        if spec.read_only {
            let readonly = if mode == PROFILE_MODE_READONLY_TWO {
                "2"
            } else {
                "1"
            };
            query.push(("readonly".to_string(), readonly.to_string()));
        }
        if let Some(query_id) = spec.query_id {
            query.push(("query_id".to_string(), query_id.to_string()));
        }
        if !reduced && let Some(timeout) = spec.timeout {
            query.push((
                "max_execution_time".to_string(),
                timeout.as_secs().max(1).to_string(),
            ));
        }
        for (name, value) in spec.params {
            query.push((format!("param_{name}"), (*value).to_string()));
        }
        query
    }

    async fn send(&self, spec: QuerySpec<'_>) -> CoreResult<RawResponse> {
        self.ensure_open()?;
        let mode = self.profile_mode.load(Ordering::Acquire);
        let response = self.send_once(&spec, mode).await?;
        if response.status.is_success() {
            if mode == PROFILE_MODE_UNKNOWN {
                self.profile_mode
                    .store(PROFILE_MODE_STANDARD, Ordering::Release);
            }
            return Ok(response);
        }
        if let Some(profile_mode) = readonly_profile_hint(response.status, &response.body)
            && profile_mode != mode
            && (spec.read_only || profile_mode == PROFILE_MODE_READONLY_ONE)
            && self.probe_profile_mode(mode, profile_mode).await
        {
            let retry = self.send_once(&spec, profile_mode).await?;
            if retry.status.is_success() {
                self.profile_mode.store(profile_mode, Ordering::Release);
                return Ok(retry);
            }
            return Err(map_clickhouse_error(retry.status, &retry.body));
        }
        Err(map_clickhouse_error(response.status, &response.body))
    }

    /// Confirms a readonly-profile fallback with a fixed internal probe instead of trusting an
    /// error that user SQL might have caused.
    async fn probe_profile_mode(&self, current: u8, candidate: u8) -> bool {
        let probe = QuerySpec {
            sql: "SELECT 1",
            params: &[],
            read_only: true,
            max_rows: 1,
            query_id: None,
            timeout: Some(TEST_TIMEOUT),
            cancel: None,
        };
        match self.send_once(&probe, current).await {
            Ok(response) if response.status.is_success() => return false,
            Ok(response) => {
                if readonly_profile_hint(response.status, &response.body) != Some(candidate) {
                    return false;
                }
            }
            Err(_) => return false,
        }
        matches!(
            self.send_once(&probe, candidate).await,
            Ok(response) if response.status.is_success()
        )
    }

    async fn send_once(&self, spec: &QuerySpec<'_>, mode: u8) -> CoreResult<RawResponse> {
        let query = self.query_parameters(spec, mode);
        let client = self.client.clone();
        let base_url = self.config.base_url.clone();
        let host_header = self.config.host_header.clone();
        let auth = self.config.auth.clone();
        let sql = spec.sql.to_string();
        let cancel = spec.cancel.cloned();

        let request_future = async move {
            let mut builder = client
                .post(&base_url)
                .query(&query)
                .header(reqwest::header::HOST, host_header)
                .header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .body(sql);
            if let Some(auth) = auth {
                builder = auth.apply(builder);
            }
            let mut response = builder.send().await.map_err(map_reqwest_error)?;
            let status = response.status();
            let summary = response
                .headers()
                .get("x-clickhouse-summary")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let mut body_bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(map_reqwest_error)? {
                append_response_chunk(&mut body_bytes, &chunk, MAX_RESPONSE_BYTES)?;
            }
            let body = String::from_utf8(body_bytes).map_err(|_| {
                CoreError::Provider("ClickHouse response is not valid UTF-8".to_string())
            })?;
            Ok::<RawResponse, CoreError>(RawResponse {
                status,
                body,
                summary,
            })
        };
        tokio::pin!(request_future);

        let result = match spec.timeout {
            Some(timeout) => tokio::select! {
                biased;
                _ = wait_cancelled(cancel.as_ref(), &self.shutdown) => {
                    Err(cancelled_error(&self.shutdown))
                }
                result = tokio::time::timeout(timeout, &mut request_future) => match result {
                    Ok(result) => result,
                    Err(_) => Err(CoreError::Timeout),
                },
            },
            None => tokio::select! {
                biased;
                _ = wait_cancelled(cancel.as_ref(), &self.shutdown) => {
                    Err(cancelled_error(&self.shutdown))
                }
                result = &mut request_future => result,
            },
        };
        match result {
            Ok(response) => Ok(response),
            Err(error) => {
                if !spec.read_only
                    && matches!(
                        error,
                        CoreError::Cancelled | CoreError::Timeout | CoreError::Connection(_)
                    )
                    && let Some(query_id) = spec.query_id
                {
                    self.spawn_kill_query(query_id);
                }
                Err(error)
            }
        }
    }

    fn spawn_kill_query(&self, query_id: &str) {
        let client = self.client.clone();
        let base_url = self.config.base_url.clone();
        let host_header = self.config.host_header.clone();
        let auth = self.config.auth.clone();
        let sql = format!(
            "KILL QUERY WHERE query_id = '{}'",
            query_id.replace('\'', "''")
        );
        let query = vec![
            ("database".to_string(), self.config.database.clone()),
            ("query_id".to_string(), format!("kill-{}", Uuid::new_v4())),
        ];
        tokio::spawn(async move {
            let future = async move {
                let mut builder = client
                    .post(&base_url)
                    .query(&query)
                    .header(reqwest::header::HOST, host_header)
                    .header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8")
                    .body(sql);
                if let Some(auth) = auth {
                    builder = auth.apply(builder);
                }
                let _ = builder.send().await;
            };
            let _ = tokio::time::timeout(KILL_QUERY_TIMEOUT, future).await;
        });
    }
}

fn append_response_chunk(body: &mut Vec<u8>, chunk: &[u8], limit: usize) -> CoreResult<()> {
    if body.len().saturating_add(chunk.len()) > limit {
        return Err(CoreError::Provider(format!(
            "ClickHouse response exceeds the {limit} byte limit"
        )));
    }
    body.extend_from_slice(chunk);
    Ok(())
}

fn readonly_profile_hint(_status: reqwest::StatusCode, body: &str) -> Option<u8> {
    if parse_clickhouse_code(body) != Some(164) {
        return None;
    }
    if body.contains("Cannot modify 'readonly' setting") {
        Some(PROFILE_MODE_READONLY_TWO)
    } else if body.contains("Cannot modify '") {
        Some(PROFILE_MODE_READONLY_ONE)
    } else {
        None
    }
}

async fn wait_cancelled(cancel: Option<&CancellationToken>, shutdown: &CancellationToken) {
    match cancel {
        Some(cancel) => {
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = shutdown.cancelled() => {}
            }
        }
        None => shutdown.cancelled().await,
    }
}

fn cancelled_error(shutdown: &CancellationToken) -> CoreError {
    if shutdown.is_cancelled() {
        CoreError::Connection("connection is closed".to_string())
    } else {
        CoreError::Cancelled
    }
}

struct QuerySpec<'a> {
    sql: &'a str,
    params: &'a [(&'a str, &'a str)],
    read_only: bool,
    max_rows: usize,
    query_id: Option<&'a str>,
    timeout: Option<Duration>,
    cancel: Option<&'a CancellationToken>,
}

struct RawResponse {
    status: reqwest::StatusCode,
    body: String,
    summary: Option<String>,
}

impl RawResponse {
    fn written_rows(&self) -> Option<u64> {
        let summary = self.summary.as_deref()?;
        let value: serde_json::Value = serde_json::from_str(summary).ok()?;
        let rows = value.get("written_rows")?;
        rows.as_u64()
            .or_else(|| rows.as_str().and_then(|text| text.parse().ok()))
    }
}

#[async_trait]
impl ConnectionProvider for ClickHouseProvider {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::ClickHouse
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        self.query_rows(metadata::TEST_CONNECTION, &[], 1, TEST_TIMEOUT)
            .await
            .map(|_| ())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        self.closed.store(true, Ordering::Release);
        self.shutdown.cancel();
        Ok(())
    }

    fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(self)
    }
}

#[async_trait]
impl SqlProvider for ClickHouseProvider {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        let result = self
            .query_rows(
                metadata::LIST_DATABASES,
                &[],
                MAX_ROWS_LIMIT,
                METADATA_TIMEOUT,
            )
            .await?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| row.first().and_then(cell_text))
            .collect())
    }

    async fn list_tables(&self, schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
        let database = schema
            .map(str::trim)
            .filter(|database| !database.is_empty())
            .unwrap_or(&self.config.database);
        let result = self
            .query_rows(
                metadata::LIST_TABLES,
                &[("database", database)],
                MAX_ROWS_LIMIT,
                METADATA_TIMEOUT,
            )
            .await?;
        let mut tables = Vec::with_capacity(result.rows.len());
        for row in result.rows {
            let Some(name) = row.first().and_then(cell_text) else {
                continue;
            };
            let engine = row.get(1).and_then(cell_text).unwrap_or_default();
            let row_estimate = row.get(2).and_then(cell_u64);
            tables.push(TableRef {
                schema: Some(database.to_string()),
                name,
                kind: metadata::engine_kind(&engine).to_string(),
                row_estimate,
            });
        }
        Ok(tables)
    }

    async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
        let database = table
            .schema
            .as_deref()
            .map(str::trim)
            .filter(|database| !database.is_empty())
            .unwrap_or(&self.config.database);
        let result = self
            .query_rows(
                metadata::DESCRIBE_TABLE,
                &[("database", database), ("table", &table.name)],
                MAX_ROWS_LIMIT,
                METADATA_TIMEOUT,
            )
            .await?;
        let mut columns = Vec::with_capacity(result.rows.len());
        for row in result.rows {
            let Some(name) = row.first().and_then(cell_text) else {
                continue;
            };
            let type_name = row.get(1).and_then(cell_text).unwrap_or_default();
            columns.push(ColumnMeta {
                name,
                nullable: Some(type_is_nullable(&type_name)),
                type_name: Some(type_name),
            });
        }
        Ok(columns)
    }

    async fn describe_object(&self, name: &str) -> CoreResult<ObjectDetails> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Query(
                "Object name must not be empty".to_string(),
            ));
        }
        let parts = parse_object_name(trimmed, Dialect::ClickHouse)
            .ok_or_else(|| CoreError::Query(format!("Invalid object name: {name}")))?;
        let (schema, table) = match parts.as_slice() {
            [table] => (self.config.database.clone(), table.clone()),
            [schema, table] => (schema.clone(), table.clone()),
            _ => return Err(CoreError::Query(format!("Invalid object name: {name}"))),
        };
        let tables = self.list_tables(Some(&schema)).await?;
        let table_ref = tables
            .into_iter()
            .find(|candidate| candidate.name == table)
            .ok_or_else(|| CoreError::Query(format!("Object not found: {name}")))?;
        let columns = self.describe_table(&table_ref).await?;
        Ok(ObjectDetails {
            schema,
            name: table_ref.name,
            kind: table_ref.kind,
            columns: columns
                .into_iter()
                .map(|column| ObjectColumn {
                    name: column.name,
                    sql_type: column.type_name.unwrap_or_default(),
                    nullable: column.nullable.unwrap_or(false),
                    default: None,
                    identity: false,
                    is_pk: false,
                })
                .collect(),
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            referenced_by: Vec::new(),
            row_estimate: table_ref.row_estimate,
            triggers: Vec::new(),
        })
    }

    async fn execute(&self, request: QueryRequest) -> CoreResult<TabularResult> {
        self.ensure_open()?;
        let read_only = sql_guard::enforce_dialect(&request, self.read_only, Dialect::ClickHouse)?;
        if !request.params.is_empty() {
            return Err(CoreError::Unsupported(
                "parameters are not supported by the ClickHouse provider",
            ));
        }

        let sql = request.sql.trim();
        validate_single_statement(sql)?;

        let max_rows = request
            .max_rows
            .unwrap_or(DEFAULT_MAX_ROWS)
            .min(MAX_ROWS_LIMIT);
        let query_id = Uuid::new_v4().to_string();
        let response = self
            .send(QuerySpec {
                sql,
                params: &[],
                read_only,
                max_rows,
                query_id: Some(&query_id),
                timeout: request.timeout,
                cancel: request.cancel.as_ref(),
            })
            .await?;

        if response.body.trim().is_empty() {
            let mut result = TabularResult::empty();
            result.rows_affected = response.written_rows();
            return Ok(result);
        }

        let decoded = decode_json_compact(&response.body, max_rows)?;
        let mut result = TabularResult::new(decoded.columns, decoded.rows);
        result.truncated = decoded.truncated;
        Ok(result)
    }

    fn preview_sql(&self, table: &TableRef, limit: usize) -> String {
        select_preview_dialect(table, limit, Dialect::ClickHouse)
    }
}

fn cell_u64(cell: &CellValue) -> Option<u64> {
    match cell {
        CellValue::Int(value) if *value >= 0 => Some(*value as u64),
        CellValue::Text(text) | CellValue::Other(text) => text.parse().ok(),
        _ => None,
    }
}

fn validate_single_statement(sql: &str) -> CoreResult<()> {
    let bytes = sql.as_bytes();
    let mut index = 0usize;
    let mut has_code = false;
    let mut statements = 0usize;
    while index < sql.len() {
        if let Some(span) = scan_clickhouse_span(bytes, index) {
            if !span.closed || span.ambiguous {
                return Err(CoreError::Query(
                    "SQL contains an unterminated or ambiguous lexical region".to_string(),
                ));
            }
            if span.kind != ClickHouseSpanKind::Comment {
                has_code = true;
            }
            index = span.end;
            continue;
        }
        let Some(ch) = sql[index..].chars().next() else {
            break;
        };
        if ch == ';' {
            if has_code {
                statements += 1;
                has_code = false;
            }
        } else if !ch.is_whitespace() {
            has_code = true;
        }
        index += ch.len_utf8();
    }
    if has_code {
        statements += 1;
    }
    if statements == 0 {
        return Err(CoreError::Query("SQL is empty".to_string()));
    }
    if statements > 1 {
        return Err(CoreError::Unsupported(
            "multiple statements are not supported by the ClickHouse provider; run one statement \
             at a time",
        ));
    }
    if has_explicit_format(sql) {
        return Err(CoreError::Unsupported(
            "explicit FORMAT clauses are not supported; remove FORMAT to receive structured results",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FormatToken {
    Word(String),
    Punct(char),
    Other,
}

fn has_explicit_format(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut index = 0usize;
    let mut depth = 0usize;
    let mut tokens: Vec<FormatToken> = Vec::new();
    while index < sql.len() {
        if let Some(span) = scan_clickhouse_span(bytes, index) {
            if depth == 0 {
                match span.kind {
                    ClickHouseSpanKind::Comment => {}
                    ClickHouseSpanKind::QuotedIdent => {
                        let content_end = span.end.saturating_sub(usize::from(span.closed));
                        let content = sql
                            .get(index + 1..content_end)
                            .unwrap_or_default()
                            .to_string();
                        tokens.push(FormatToken::Word(content));
                    }
                    ClickHouseSpanKind::String => tokens.push(FormatToken::Other),
                }
            }
            index = span.end;
            continue;
        }
        let Some(ch) = sql[index..].chars().next() else {
            break;
        };
        if ch == '(' {
            depth += 1;
            if depth == 0 {
                tokens.push(FormatToken::Punct('('));
            }
            index += ch.len_utf8();
            continue;
        }
        if ch == ')' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                tokens.push(FormatToken::Punct(')'));
            }
            index += ch.len_utf8();
            continue;
        }
        if ch.is_whitespace() {
            index += ch.len_utf8();
            continue;
        }
        if ch.is_alphabetic() || ch == '_' {
            let start = index;
            index += ch.len_utf8();
            while index < sql.len() {
                let Some(next) = sql[index..].chars().next() else {
                    break;
                };
                if !(next.is_alphanumeric() || next == '_' || next == '$') {
                    break;
                }
                index += next.len_utf8();
            }
            if depth == 0 {
                tokens.push(FormatToken::Word(sql[start..index].to_string()));
            }
            continue;
        }
        if depth == 0 {
            tokens.push(FormatToken::Punct(ch));
        }
        index += ch.len_utf8();
    }

    while matches!(tokens.last(), Some(FormatToken::Punct(';'))) {
        tokens.pop();
    }
    tokens.iter().enumerate().any(|(index, token)| {
        let FormatToken::Word(word) = token else {
            return false;
        };
        if !word.eq_ignore_ascii_case("FORMAT") {
            return false;
        }
        let Some(FormatToken::Word(format_name)) = tokens.get(index + 1) else {
            return false;
        };
        if matches!(
            format_name.to_ascii_uppercase().as_str(),
            "AS" | "FROM"
                | "GROUP"
                | "HAVING"
                | "INTO"
                | "JOIN"
                | "LIMIT"
                | "ON"
                | "ORDER"
                | "SELECT"
                | "SETTINGS"
                | "UNION"
                | "WHERE"
        ) {
            return false;
        }
        // The FORMAT clause ends the query, optionally followed by `SETTINGS ...`.
        match tokens.get(index + 2) {
            None | Some(FormatToken::Punct(';')) => true,
            Some(FormatToken::Word(next)) => next.eq_ignore_ascii_case("SETTINGS"),
            Some(FormatToken::Other) => false,
            Some(FormatToken::Punct(_)) => false,
        }
    })
}

/// Maps a ClickHouse HTTP status and exception body to a [`CoreError`].
pub fn map_clickhouse_error(status: reqwest::StatusCode, body: &str) -> CoreError {
    let code = parse_clickhouse_code(body);
    let snippet = body_snippet(body);
    let message = match code {
        Some(code) if !snippet.is_empty() => format!("ClickHouse error {code}: {snippet}"),
        Some(code) => format!("ClickHouse error {code}"),
        None if !snippet.is_empty() => {
            format!("HTTP {}: {snippet}", status.as_u16())
        }
        None => format!("HTTP {}", status.as_u16()),
    };

    if matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) || matches!(code, Some(516 | 497))
    {
        return CoreError::Auth(message);
    }
    match code {
        Some(164) => CoreError::ReadOnlyViolation(message),
        Some(159 | 209) => CoreError::Timeout,
        Some(394) => CoreError::Cancelled,
        Some(_) => CoreError::Query(message),
        None if status.is_server_error() => CoreError::Provider(message),
        None => CoreError::Query(message),
    }
}

fn parse_clickhouse_code(body: &str) -> Option<u32> {
    let start = body.find("Code: ")? + "Code: ".len();
    let digits: String = body[start..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn body_snippet(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_ERROR_BODY_CHARS {
        return collapsed;
    }
    let mut snippet: String = collapsed.chars().take(MAX_ERROR_BODY_CHARS - 1).collect();
    snippet.push('…');
    snippet
}

/// Factory registering the ClickHouse provider.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClickHouseProviderFactory;

#[async_trait]
impl ProviderFactory for ClickHouseProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::ClickHouse
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::ClickHouse
            && matches!(&profile.auth, AuthMethod::Credentials { .. })
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let config = ClickHouseConfig::from_profile(profile, secrets.as_ref())?;
        let provider = ClickHouseProvider::open(profile.id, profile.read_only, config)?;
        Ok(Arc::new(provider))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use kestrel_core::{
        Environment, InMemorySecretStore, QueryRequest, SecretKey, ensure_writable,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn make_profile(host: &str) -> ConnectionProfile {
        let id = Uuid::new_v4();
        ConnectionProfile::new(
            "analytics",
            ServiceKind::ClickHouse,
            Environment::Dev,
            host,
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(id),
            },
        )
    }

    fn secrets(profile: &ConnectionProfile) -> Arc<InMemorySecretStore> {
        let store = InMemorySecretStore::new();
        if let Some(key) = profile.auth.secret_key() {
            store.set(key, "secret").unwrap();
        }
        Arc::new(store)
    }

    async fn open_provider(profile: &ConnectionProfile) -> Arc<ClickHouseProvider> {
        let config = ClickHouseConfig::from_profile(profile, secrets(profile).as_ref()).unwrap();
        Arc::new(ClickHouseProvider::open(profile.id, profile.read_only, config).unwrap())
    }

    struct MockServer {
        address: std::net::SocketAddr,
        handle: tokio::task::JoinHandle<String>,
    }

    async fn mock_server(
        status: &'static str,
        headers: &'static str,
        body: &'static str,
        delay: Duration,
    ) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&request);
                if let Some(header_end) = text.find("\r\n\r\n") {
                    let headers = &text[..header_end];
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("content-length:")
                                .or_else(|| line.strip_prefix("Content-Length:"))
                        })
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
            }
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
            String::from_utf8_lossy(&request).to_string()
        });
        MockServer { address, handle }
    }

    fn profile_for(address: std::net::SocketAddr) -> ConnectionProfile {
        let mut profile = make_profile("127.0.0.1");
        profile.port = Some(address.port());
        profile
    }

    async fn mock_server_sequence(
        responses: Vec<(&'static str, &'static str)>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let read = stream.read(&mut buffer).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request);
                    if let Some(header_end) = text.find("\r\n\r\n") {
                        let headers = &text[..header_end];
                        let content_length = headers
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("content-length:")
                                    .or_else(|| line.strip_prefix("Content-Length:"))
                            })
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if request.len() >= header_end + 4 + content_length {
                            break;
                        }
                    }
                }
                requests.push(String::from_utf8_lossy(&request).to_string());
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
            requests
        });
        (address, handle)
    }

    #[test]
    fn factory_accepts_only_clickhouse_credential_profiles() {
        let factory = ClickHouseProviderFactory;
        let profile = make_profile("clickhouse.internal");
        assert!(factory.supports(&profile));

        let mut wrong_kind = profile.clone();
        wrong_kind.kind = ServiceKind::Postgres;
        assert!(!factory.supports(&wrong_kind));

        let mut windows = profile;
        windows.auth = AuthMethod::WindowsAuth;
        assert!(!factory.supports(&windows));
    }

    #[tokio::test]
    async fn read_only_blocks_writes_before_network_io() {
        let mut profile = make_profile("127.0.0.1");
        profile.read_only = true;
        profile.port = Some(1);
        let provider = open_provider(&profile).await;

        let error = provider
            .execute(QueryRequest::new("INSERT INTO t VALUES (1)"))
            .await
            .unwrap_err();
        assert!(matches!(error, CoreError::ReadOnlyViolation(_)));

        let error = ensure_writable(provider.read_only()).unwrap_err();
        assert!(matches!(error, CoreError::ReadOnlyViolation(_)));
    }

    #[tokio::test]
    async fn write_queries_are_allowed_when_writable_but_multi_statements_are_rejected() {
        let mut profile = make_profile("127.0.0.1");
        profile.port = Some(1);
        let provider = open_provider(&profile).await;

        let error = provider
            .execute(QueryRequest::new("SELECT 1; SELECT 2"))
            .await
            .unwrap_err();
        assert!(matches!(error, CoreError::Unsupported(_)));

        for sql in [
            "SELECT * FROM t FORMAT JSON",
            "SELECT * FROM t FORMAT `JSON`",
            "SELECT * FROM t FORMAT \"JSON\"",
            "SELECT * FROM t FORMAT JSON SETTINGS max_threads=1",
        ] {
            let error = provider.execute(QueryRequest::new(sql)).await.unwrap_err();
            assert!(matches!(error, CoreError::Unsupported(_)), "{sql}: {error}");
        }

        let error = provider
            .execute(QueryRequest::new("   "))
            .await
            .unwrap_err();
        assert!(matches!(error, CoreError::Query(_)));
    }

    #[tokio::test]
    async fn capabilities_and_disconnect() {
        let profile = make_profile("clickhouse.internal");
        let provider = open_provider(&profile).await;
        assert_eq!(provider.kind(), ServiceKind::ClickHouse);
        assert!(provider.clone().as_sql().is_some());
        assert!(provider.clone().as_sql_admin().is_none());

        provider.disconnect().await.unwrap();
        assert!(matches!(
            provider.test_connection().await,
            Err(CoreError::Connection(_))
        ));
    }

    #[tokio::test]
    async fn executes_json_compact_and_sets_read_only_settings() {
        let mock = mock_server(
            "200 OK",
            "",
            r#"{"meta":[{"name":"n","type":"UInt64"},{"name":"name","type":"Nullable(String)"}],"data":[["1","a"],["2",null]]}"#,
            Duration::ZERO,
        )
        .await;
        let profile = profile_for(mock.address);
        let provider = open_provider(&profile).await;

        let result = provider
            .execute(
                QueryRequest::new("SELECT 1 AS n, 'a' AS name")
                    .with_max_rows(2)
                    .with_read_only(true),
            )
            .await
            .unwrap();
        assert_eq!(result.columns.len(), 2);
        assert_eq!(result.rows.len(), 2);
        assert!(!result.truncated);
        let request = mock.handle.await.unwrap();
        assert!(request.contains("readonly=1"));
        assert!(request.contains("default_format=JSONCompact"));
        assert!(request.contains("max_result_rows=3"));
        assert!(request.contains("result_overflow_mode=break"));
        assert!(request.contains("http_write_exception_in_output_format=1"));
        assert!(request.contains("output_format_json_quote_decimals=1"));
        assert!(request.contains("output_format_json_quote_64bit_integers=1"));
        assert!(request.contains("output_format_json_quote_denormals=1"));
    }

    #[test]
    fn explicit_format_detection_avoids_column_names() {
        assert!(has_explicit_format("SELECT 1 FORMAT JSON"));
        assert!(has_explicit_format("SELECT 1 FORMAT `JSON`"));
        assert!(has_explicit_format(
            "SELECT 1 FORMAT JSON SETTINGS max_threads=1"
        ));
        assert!(!has_explicit_format("SELECT format FROM settings"));
        assert!(!has_explicit_format("SELECT format AS settings FROM t"));
        assert!(!has_explicit_format("SELECT formatDateTime(now()) FROM t"));
    }

    #[test]
    fn classifies_readonly_profile_fallback_errors() {
        let readonly_setting = reqwest::StatusCode::INTERNAL_SERVER_ERROR;
        assert_eq!(
            readonly_profile_hint(
                readonly_setting,
                "Code: 164. DB::Exception: Cannot modify 'readonly' setting in readonly mode.",
            ),
            Some(PROFILE_MODE_READONLY_TWO)
        );
        assert_eq!(
            readonly_profile_hint(
                readonly_setting,
                "Code: 164. DB::Exception: Cannot modify 'max_result_rows' setting in readonly mode.",
            ),
            Some(PROFILE_MODE_READONLY_ONE)
        );
        assert_eq!(
            readonly_profile_hint(
                readonly_setting,
                "Code: 164. DB::Exception: Cannot execute query in readonly mode.",
            ),
            None
        );
    }

    #[tokio::test]
    async fn query_parameters_adapt_to_readonly_profile_modes() {
        let profile = make_profile("clickhouse.internal");
        let provider = open_provider(&profile).await;
        let spec = QuerySpec {
            sql: "SELECT 1",
            params: &[],
            read_only: true,
            max_rows: 9,
            query_id: Some("qid"),
            timeout: Some(Duration::from_secs(4)),
            cancel: None,
        };
        fn value<'a>(query: &'a [(String, String)], name: &str) -> Option<&'a str> {
            query
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        }

        let standard = provider.query_parameters(&spec, PROFILE_MODE_UNKNOWN);
        assert_eq!(value(&standard, "readonly"), Some("1"));
        assert_eq!(value(&standard, "max_result_rows"), Some("10"));
        assert_eq!(value(&standard, "max_execution_time"), Some("4"));

        let profile_two = provider.query_parameters(&spec, PROFILE_MODE_READONLY_TWO);
        assert_eq!(value(&profile_two, "readonly"), Some("2"));
        assert_eq!(value(&profile_two, "max_result_rows"), Some("10"));

        let profile_one = provider.query_parameters(&spec, PROFILE_MODE_READONLY_ONE);
        assert_eq!(value(&profile_one, "readonly"), Some("1"));
        assert_eq!(value(&profile_one, "default_format"), Some("JSONCompact"));
        assert_eq!(
            value(&profile_one, "http_write_exception_in_output_format"),
            None
        );
        assert_eq!(
            value(&profile_one, "output_format_json_quote_64bit_integers"),
            None
        );
        assert_eq!(value(&profile_one, "max_result_rows"), None);
        assert_eq!(value(&profile_one, "result_overflow_mode"), None);
        assert_eq!(value(&profile_one, "max_execution_time"), None);

        let writable = QuerySpec {
            read_only: false,
            ..spec
        };
        let writable_params = provider.query_parameters(&writable, PROFILE_MODE_UNKNOWN);
        assert_eq!(value(&writable_params, "readonly"), None);
    }

    #[tokio::test]
    async fn user_query_error_does_not_downgrade_profile_mode() {
        let (address, handle) = mock_server_sequence(vec![
            (
                "500 Internal Server Error",
                "Code: 164. DB::Exception: Cannot modify 'readonly' setting in readonly mode.",
            ),
            ("200 OK", ""),
        ])
        .await;
        let provider = open_provider(&profile_for(address)).await;
        let error = provider
            .execute(QueryRequest::new("SELECT 1").with_read_only(true))
            .await
            .unwrap_err();
        assert!(matches!(error, CoreError::ReadOnlyViolation(_)), "{error}");

        let requests = handle.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("SELECT 1"), "{}", requests[1]);
        assert!(
            requests
                .iter()
                .all(|request| !request.contains("readonly=2")),
            "{requests:?}"
        );
        assert_eq!(
            provider.profile_mode.load(Ordering::Acquire),
            PROFILE_MODE_UNKNOWN
        );
    }

    #[tokio::test]
    async fn readonly_profile_fallback_is_confirmed_by_fixed_probe() {
        let (address, handle) = mock_server_sequence(vec![
            (
                "500 Internal Server Error",
                "Code: 164. DB::Exception: Cannot modify 'max_result_rows' setting in readonly mode.",
            ),
            (
                "500 Internal Server Error",
                "Code: 164. DB::Exception: Cannot modify 'max_result_rows' setting in readonly mode.",
            ),
            ("200 OK", ""),
            (
                "200 OK",
                r#"{"meta":[{"name":"n","type":"UInt8"}],"data":[[42]]}"#,
            ),
        ])
        .await;
        let provider = open_provider(&profile_for(address)).await;
        let result = provider
            .execute(QueryRequest::new("SELECT 42 AS n").with_read_only(true))
            .await
            .unwrap();
        assert_eq!(result.rows.len(), 1);

        let requests = handle.await.unwrap();
        assert_eq!(requests.len(), 4);
        for probe in &requests[1..=2] {
            assert!(probe.contains("SELECT 1"), "{probe}");
        }
        for reduced in &requests[2..=3] {
            assert!(reduced.contains("readonly=1"), "{reduced}");
            assert!(!reduced.contains("max_result_rows"), "{reduced}");
            assert!(
                !reduced.contains("http_write_exception_in_output_format"),
                "{reduced}"
            );
            assert!(
                !reduced.contains("output_format_json_quote_64bit_integers"),
                "{reduced}"
            );
        }
        assert_eq!(
            provider.profile_mode.load(Ordering::Acquire),
            PROFILE_MODE_READONLY_ONE
        );
    }

    #[test]
    fn caps_response_chunks() {
        let mut body = Vec::new();
        append_response_chunk(&mut body, b"abc", 3).unwrap();
        assert_eq!(body, b"abc");
        let error = append_response_chunk(&mut body, b"d", 3).unwrap_err();
        assert!(matches!(error, CoreError::Provider(_)), "{error}");
        assert_eq!(body, b"abc");
    }

    #[tokio::test]
    async fn truncates_rows_beyond_max_rows() {
        let mock = mock_server(
            "200 OK",
            "",
            r#"{"meta":[{"name":"n","type":"UInt8"}],"data":[[1],[2],[3]]}"#,
            Duration::ZERO,
        )
        .await;
        let profile = profile_for(mock.address);
        let provider = open_provider(&profile).await;

        let result = provider
            .execute(QueryRequest::new("SELECT * FROM t").with_max_rows(2))
            .await
            .unwrap();
        assert_eq!(result.rows.len(), 2);
        assert!(result.truncated);
    }

    #[tokio::test]
    async fn empty_success_response_reports_written_rows() {
        let mock = mock_server(
            "200 OK",
            "X-ClickHouse-Summary: {\"written_rows\":\"7\"}\r\n",
            "",
            Duration::ZERO,
        )
        .await;
        let profile = profile_for(mock.address);
        let provider = open_provider(&profile).await;

        let result = provider
            .execute(QueryRequest::new("INSERT INTO t VALUES (1)"))
            .await
            .unwrap();
        assert!(result.rows.is_empty());
        assert_eq!(result.rows_affected, Some(7));
    }

    #[tokio::test]
    async fn maps_clickhouse_errors() {
        let error = map_clickhouse_error(
            reqwest::StatusCode::UNAUTHORIZED,
            "Code: 516. DB::Exception: Authentication failed",
        );
        assert!(matches!(error, CoreError::Auth(_)));

        let error = map_clickhouse_error(
            reqwest::StatusCode::BAD_REQUEST,
            "Code: 164. DB::Exception: Cannot execute query in readonly mode",
        );
        assert!(matches!(error, CoreError::ReadOnlyViolation(_)));

        let error = map_clickhouse_error(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "Code: 159. DB::Exception: Timeout exceeded",
        );
        assert!(matches!(error, CoreError::Timeout));

        let error = map_clickhouse_error(
            reqwest::StatusCode::BAD_REQUEST,
            "Code: 62. DB::Exception: Syntax error",
        );
        assert!(matches!(error, CoreError::Query(_)));
    }

    #[tokio::test]
    async fn cancellation_and_timeout_abort_the_request() {
        let mock = mock_server(
            "200 OK",
            "",
            r#"{"meta":[{"name":"n","type":"UInt8"}],"data":[[1]]}"#,
            Duration::from_secs(5),
        )
        .await;
        let profile = profile_for(mock.address);
        let provider = open_provider(&profile).await;
        let cancel = CancellationToken::new();
        let canceller = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            canceller.cancel();
        });
        let error = provider
            .execute(QueryRequest::new("SELECT 1").with_cancel(cancel))
            .await
            .unwrap_err();
        assert!(matches!(error, CoreError::Cancelled));

        let mock = mock_server(
            "200 OK",
            "",
            r#"{"meta":[{"name":"n","type":"UInt8"}],"data":[[1]]}"#,
            Duration::from_secs(5),
        )
        .await;
        let profile = profile_for(mock.address);
        let provider = open_provider(&profile).await;
        let error = provider
            .execute(QueryRequest::new("SELECT 1").with_timeout(Duration::from_millis(50)))
            .await
            .unwrap_err();
        assert!(matches!(error, CoreError::Timeout));
    }

    #[tokio::test]
    async fn metadata_queries_use_system_tables() {
        let mock = mock_server(
            "200 OK",
            "",
            r#"{"meta":[{"name":"name","type":"String"}],"data":[["analytics"],["default"]]}"#,
            Duration::ZERO,
        )
        .await;
        let profile = profile_for(mock.address);
        let provider = open_provider(&profile).await;
        assert_eq!(
            provider.list_databases().await.unwrap(),
            vec!["analytics".to_string(), "default".to_string()]
        );
        let request = mock.handle.await.unwrap();
        assert!(request.contains("system.databases"));
    }

    #[tokio::test]
    async fn lists_tables_and_describes_columns() {
        let mock = mock_server(
            "200 OK",
            "",
            r#"{"meta":[{"name":"name","type":"String"},{"name":"engine","type":"String"},{"name":"total_rows","type":"Nullable(UInt64)"}],"data":[["events","MergeTree","42"],["daily","MaterializedView",null]]}"#,
            Duration::ZERO,
        )
        .await;
        let profile = profile_for(mock.address);
        let provider = open_provider(&profile).await;
        let tables = provider.list_tables(Some("analytics")).await.unwrap();
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[0].name, "events");
        assert_eq!(tables[0].kind, "table");
        assert_eq!(tables[0].row_estimate, Some(42));
        assert_eq!(tables[1].kind, "view");
        assert_eq!(tables[1].row_estimate, None);

        let mock = mock_server(
            "200 OK",
            "",
            r#"{"meta":[{"name":"name","type":"String"},{"name":"type","type":"String"}],"data":[["id","UInt64"],["label","Nullable(String)"]]}"#,
            Duration::ZERO,
        )
        .await;
        let profile = profile_for(mock.address);
        let provider = open_provider(&profile).await;
        let columns = provider
            .describe_table(&TableRef {
                schema: Some("analytics".to_string()),
                name: "events".to_string(),
                kind: "table".to_string(),
                row_estimate: None,
            })
            .await
            .unwrap();
        assert_eq!(columns.len(), 2);
        assert_eq!(columns[0].nullable, Some(false));
        assert_eq!(columns[1].nullable, Some(true));
    }
}
