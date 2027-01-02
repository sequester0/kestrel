//! Snowflake SQL REST API provider.

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use kestrel_core::snowflake_lex::{SnowflakeSpanKind, scan_snowflake_span};
use kestrel_core::{
    AuthMethod, CancellationToken, CellValue, ColumnMeta, ConnectionProfile, ConnectionProvider,
    CoreError, CoreResult, Dialect, ObjectColumn, ObjectDetails, ProviderFactory, QueryRequest,
    SecretStore, ServiceKind, SqlProvider, TableRef, TabularResult, ensure_writable,
    parse_object_name, select_preview_dialect, sql_guard,
};
use kestrel_provider_http::{encode_segment, map_reqwest_error, reqwest};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::config::SnowflakeConfig;
use crate::decode::{DecodedResult, decode_result_set};
use crate::error::{map_snowflake_error, snowflake_error_in_body};
use crate::metadata;

/// Default number of rows returned for a query when the caller does not specify a limit.
pub const DEFAULT_MAX_ROWS: usize = 5_000;
/// Hard upper bound accepted for [`QueryRequest::max_rows`].
pub const MAX_ROWS_LIMIT: usize = 100_000;

const TEST_TIMEOUT: Duration = Duration::from_secs(15);
const METADATA_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_SUBMIT_WAIT_SECONDS: u64 = 10;
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(3);
const TOKEN_TYPE_HEADER: &str = "x-snowflake-authorization-token-type";

/// Snowflake connection backed by the SQL REST API.
pub struct SnowflakeProvider {
    id: Uuid,
    read_only: bool,
    config: Arc<SnowflakeConfig>,
    client: reqwest::Client,
    closed: AtomicBool,
    shutdown: CancellationToken,
    active: Mutex<HashSet<String>>,
}

impl SnowflakeProvider {
    /// Builds a provider from an already resolved configuration.
    pub fn open(id: Uuid, read_only: bool, config: SnowflakeConfig) -> CoreResult<Self> {
        let client = config.build_client()?;
        Ok(Self {
            id,
            read_only,
            config: Arc::new(config),
            client,
            closed: AtomicBool::new(false),
            shutdown: CancellationToken::new(),
            active: Mutex::new(HashSet::new()),
        })
    }

    fn ensure_open(&self) -> CoreResult<()> {
        if self.closed.load(Ordering::Acquire) {
            Err(CoreError::Connection("connection is closed".to_string()))
        } else {
            Ok(())
        }
    }

    fn activate(&self, handle: &str) {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(handle.to_string());
    }

    fn deactivate(&self, handle: &str) {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(handle);
    }

    fn statement_url(&self, handle: &str) -> String {
        format!(
            "{}/api/v2/statements/{}",
            self.config.base_url,
            encode_segment(handle)
        )
    }

    fn submit_body(&self, sql: &str, submit_timeout_seconds: u64) -> Value {
        let mut body = json!({
            "statement": sql,
            "timeout": submit_timeout_seconds,
            "parameters": { "MULTI_STATEMENT_COUNT": 1 },
        });
        if let Some(database) = &self.config.database {
            body["database"] = Value::String(database.clone());
        }
        body
    }

    async fn send_request(
        &self,
        method: Method,
        url: String,
        body: Option<&Value>,
        query: &[(&str, String)],
    ) -> CoreResult<(StatusCode, String)> {
        let (token, token_type) = self.config.auth.authorization()?;
        let mut request = self
            .client
            .request(method, url)
            .header(HOST, &self.config.host_header)
            .header(ACCEPT, "application/json")
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(TOKEN_TYPE_HEADER, token_type);
        if let Some(body) = body {
            let bytes = serde_json::to_vec(body)
                .map_err(|err| CoreError::Internal(format!("encode Snowflake request: {err}")))?;
            request = request.header(CONTENT_TYPE, "application/json").body(bytes);
        }
        for (name, value) in query {
            request = request.query(&[(name, value)]);
        }
        let response = request.send().await.map_err(map_reqwest_error)?;
        let status = response.status();
        let body = read_body(response, MAX_RESPONSE_BYTES).await?;
        Ok((status, body))
    }

    async fn guarded<T>(
        &self,
        future: impl Future<Output = CoreResult<T>>,
        cancel: Option<&CancellationToken>,
        deadline: Option<Instant>,
    ) -> CoreResult<Result<T, Guard>> {
        let mut future = std::pin::pin!(future);
        let interrupt = async {
            tokio::select! {
                _ = self.shutdown.cancelled() => Guard::Cancelled,
                _ = async {
                    match cancel {
                        Some(cancel) => cancel.cancelled().await,
                        None => std::future::pending::<()>().await,
                    }
                } => Guard::Cancelled,
                _ = async {
                    match deadline {
                        Some(deadline) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => Guard::TimedOut,
            }
        };
        tokio::select! {
            result = &mut future => result.map(Ok),
            guard = interrupt => Ok(Err(guard)),
        }
    }

    async fn wait_interval(
        &self,
        cancel: Option<&CancellationToken>,
        deadline: Instant,
    ) -> CoreResult<Result<(), Guard>> {
        self.guarded(
            async {
                tokio::time::sleep(POLL_INTERVAL).await;
                Ok(())
            },
            cancel,
            Some(deadline),
        )
        .await
    }

    /// Fetches the statement status (and optionally one result partition), polling until the
    /// statement completes. Cancels the statement when the caller cancels or the deadline passes.
    async fn wait_for_statement(
        &self,
        handle: &str,
        partition: Option<usize>,
        deadline: Instant,
        cancel: Option<&CancellationToken>,
    ) -> CoreResult<Value> {
        let query = partition
            .map(|partition| vec![("partition", partition.to_string())])
            .unwrap_or_default();
        loop {
            let url = self.statement_url(handle);
            let request = self.send_request(Method::GET, url, None, &query);
            match self.guarded(request, cancel, Some(deadline)).await? {
                Ok((status, body)) => {
                    if !status.is_success() {
                        return Err(map_snowflake_error(status, &body));
                    }
                    snowflake_error_in_body(&body)?;
                    let value = parse_json(&body)?;
                    if is_complete(&value) {
                        return Ok(value);
                    }
                    if status != StatusCode::ACCEPTED && handle_of(&value).is_none() {
                        return Err(CoreError::Query(
                            "malformed Snowflake response: statement did not complete and has \
                             no handle"
                                .to_string(),
                        ));
                    }
                }
                Err(Guard::Cancelled) => {
                    self.cancel_statement(handle).await;
                    return Err(CoreError::Cancelled);
                }
                Err(Guard::TimedOut) => {
                    self.cancel_statement(handle).await;
                    return Err(CoreError::Timeout);
                }
            }
            match self.wait_interval(cancel, deadline).await? {
                Ok(()) => {}
                Err(Guard::Cancelled) => {
                    self.cancel_statement(handle).await;
                    return Err(CoreError::Cancelled);
                }
                Err(Guard::TimedOut) => {
                    self.cancel_statement(handle).await;
                    return Err(CoreError::Timeout);
                }
            }
        }
    }

    async fn cancel_statement(&self, handle: &str) {
        let Ok((token, token_type)) = self.config.auth.authorization() else {
            return;
        };
        let url = format!("{}/cancel", self.statement_url(handle));
        let request = self
            .client
            .post(url)
            .header(HOST, &self.config.host_header)
            .header(ACCEPT, "application/json")
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(TOKEN_TYPE_HEADER, token_type)
            .header(CONTENT_TYPE, "application/json")
            .body("{}")
            .timeout(CANCEL_TIMEOUT);
        let _ = request.send().await;
    }

    async fn run_statement(
        &self,
        sql: &str,
        max_rows: usize,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> CoreResult<DecodedResult> {
        self.ensure_open()?;
        let deadline = Instant::now() + timeout;
        let submit_timeout = timeout.as_secs().clamp(1, MAX_SUBMIT_WAIT_SECONDS);
        let body = self.submit_body(sql, submit_timeout);
        let url = format!("{}/api/v2/statements", self.config.base_url);
        let (status, text) = match self
            .guarded(
                self.send_request(Method::POST, url, Some(&body), &[]),
                cancel,
                Some(deadline),
            )
            .await?
        {
            Ok(response) => response,
            Err(Guard::Cancelled) => return Err(CoreError::Cancelled),
            Err(Guard::TimedOut) => return Err(CoreError::Timeout),
        };
        if !status.is_success() {
            return Err(map_snowflake_error(status, &text));
        }
        snowflake_error_in_body(&text)?;
        let mut value = parse_json(&text)?;
        let mut handle = handle_of(&value);
        let mut activated = false;

        if !is_complete(&value) {
            let Some(statement_handle) = handle.clone() else {
                return Err(CoreError::Query(
                    "malformed Snowflake response: missing statement handle".to_string(),
                ));
            };
            self.activate(&statement_handle);
            activated = true;
            match self
                .wait_for_statement(&statement_handle, None, deadline, cancel)
                .await
            {
                Ok(completed) => {
                    value = completed;
                    handle = Some(statement_handle);
                }
                Err(err) => {
                    self.deactivate(&statement_handle);
                    return Err(err);
                }
            }
        }

        let result = async {
            let decoded = decode_result_set(&value, max_rows)?;
            let mut columns = decoded.columns;
            let mut rows = decoded.rows;
            let mut truncated = decoded.truncated;
            let partitions = partition_count(&value);
            let Some(statement_handle) = handle.as_deref() else {
                return Ok(DecodedResult {
                    columns,
                    rows,
                    truncated,
                });
            };
            if partitions > 1 && !activated {
                self.activate(statement_handle);
                activated = true;
            }
            for partition in 1..partitions {
                if rows.len() >= max_rows {
                    truncated = true;
                    break;
                }
                let remaining = max_rows - rows.len();
                let page = self
                    .wait_for_statement(statement_handle, Some(partition), deadline, cancel)
                    .await?;
                let page = decode_result_set(&page, remaining)?;
                if columns.is_empty() {
                    columns = page.columns;
                }
                truncated |= page.truncated;
                rows.extend(page.rows);
                if page.truncated {
                    break;
                }
            }
            Ok(DecodedResult {
                columns,
                rows,
                truncated,
            })
        }
        .await;
        if activated && let Some(statement_handle) = handle.as_deref() {
            self.deactivate(statement_handle);
        }
        result
    }

    async fn query_rows(
        &self,
        sql: &str,
        max_rows: usize,
        timeout: Duration,
    ) -> CoreResult<DecodedResult> {
        self.run_statement(sql, max_rows, timeout, None).await
    }
}

enum Guard {
    Cancelled,
    TimedOut,
}

async fn read_body(mut response: reqwest::Response, max_bytes: usize) -> CoreResult<String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(map_reqwest_error)? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(CoreError::Provider(format!(
                "Snowflake response exceeded the {} byte limit",
                max_bytes
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| {
        CoreError::Query("malformed Snowflake response: body is not valid UTF-8".to_string())
    })
}

fn parse_json(body: &str) -> CoreResult<Value> {
    serde_json::from_str(body)
        .map_err(|err| CoreError::Query(format!("malformed Snowflake response JSON: {err}")))
}

fn is_complete(value: &Value) -> bool {
    value.get("resultSetMetaData").is_some() || value.get("data").is_some()
}

fn handle_of(value: &Value) -> Option<String> {
    value
        .get("statementHandle")
        .and_then(Value::as_str)
        .filter(|handle| !handle.is_empty())
        .map(str::to_string)
}

fn partition_count(value: &Value) -> usize {
    value
        .get("resultSetMetaData")
        .and_then(|metadata| metadata.get("partitionInfo"))
        .and_then(Value::as_array)
        .map(|partitions| partitions.len())
        .unwrap_or(1)
        .max(1)
}

fn cell_text(cell: &CellValue) -> Option<String> {
    match cell {
        CellValue::Text(text) | CellValue::Other(text) => Some(text.to_string()),
        CellValue::Int(value) => Some(value.to_string()),
        CellValue::Float(value) => Some(value.to_string()),
        CellValue::Bool(value) => Some(value.to_string()),
        CellValue::Null | CellValue::Bytes(_) => None,
    }
}

fn cell_u64(cell: &CellValue) -> Option<u64> {
    match cell {
        CellValue::Int(value) if *value >= 0 => Some(*value as u64),
        CellValue::Text(text) | CellValue::Other(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn cell_bool(cell: &CellValue) -> Option<bool> {
    match cell {
        CellValue::Bool(value) => Some(*value),
        CellValue::Text(text) | CellValue::Other(text) => {
            match text.trim().to_ascii_uppercase().as_str() {
                "YES" | "TRUE" | "1" => Some(true),
                "NO" | "FALSE" | "0" => Some(false),
                _ => None,
            }
        }
        _ => None,
    }
}

#[async_trait]
impl ConnectionProvider for SnowflakeProvider {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Snowflake
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        self.query_rows(metadata::TEST_CONNECTION, 1, TEST_TIMEOUT)
            .await
            .map(|_| ())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        self.closed.store(true, Ordering::Release);
        self.shutdown.cancel();
        let handles: Vec<String> = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain()
            .collect();
        for handle in handles {
            self.cancel_statement(&handle).await;
        }
        Ok(())
    }

    fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(self)
    }
}

#[async_trait]
impl SqlProvider for SnowflakeProvider {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        let result = self
            .query_rows(metadata::LIST_DATABASES, MAX_ROWS_LIMIT, METADATA_TIMEOUT)
            .await?;
        let name_column = result
            .columns
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case("name"))
            .unwrap_or(0);
        let mut seen = HashSet::new();
        let mut databases = Vec::new();
        for row in result.rows {
            if let Some(name) = row.get(name_column).and_then(cell_text)
                && !name.is_empty()
                && seen.insert(name.clone())
            {
                databases.push(name);
            }
        }
        Ok(databases)
    }

    async fn list_tables(&self, schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
        let sql = metadata::list_tables_sql(self.config.database.as_deref(), schema);
        let result = self
            .query_rows(&sql, MAX_ROWS_LIMIT, METADATA_TIMEOUT)
            .await?;
        let mut tables = Vec::with_capacity(result.rows.len());
        for row in result.rows {
            let Some(name) = row.get(1).and_then(cell_text) else {
                continue;
            };
            let schema = row.first().and_then(cell_text);
            let kind = row
                .get(2)
                .and_then(cell_text)
                .map(|kind| metadata::table_kind(&kind).to_string())
                .unwrap_or_else(|| "table".to_string());
            tables.push(TableRef {
                schema,
                name,
                kind,
                row_estimate: row.get(3).and_then(cell_u64),
            });
        }
        Ok(tables)
    }

    async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
        let sql = metadata::describe_table_sql(
            self.config.database.as_deref(),
            table.schema.as_deref(),
            &table.name,
        );
        let result = self
            .query_rows(&sql, MAX_ROWS_LIMIT, METADATA_TIMEOUT)
            .await?;
        let mut columns = Vec::with_capacity(result.rows.len());
        for row in result.rows {
            let Some(name) = row.first().and_then(cell_text) else {
                continue;
            };
            columns.push(ColumnMeta {
                name,
                type_name: row.get(1).and_then(cell_text),
                nullable: row.get(2).and_then(cell_bool),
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
        let parts = parse_object_name(trimmed, Dialect::Snowflake)
            .ok_or_else(|| CoreError::Query(format!("Invalid object name: {name}")))?;
        let (schema, table) = match parts.as_slice() {
            [table] => (None, table.clone()),
            [schema, table] => (Some(schema.clone()), table.clone()),
            [database, schema, table] => {
                if self
                    .config
                    .database
                    .as_deref()
                    .is_some_and(|active| !active.eq_ignore_ascii_case(database))
                {
                    return Err(CoreError::Query(format!(
                        "Object is outside the active database: {name}"
                    )));
                }
                (Some(schema.clone()), table.clone())
            }
            _ => return Err(CoreError::Query(format!("Invalid object name: {name}"))),
        };
        let tables = self.list_tables(schema.as_deref()).await?;
        let table_ref = tables
            .iter()
            .find(|candidate| candidate.name == table)
            .or_else(|| {
                tables
                    .iter()
                    .find(|candidate| candidate.name.eq_ignore_ascii_case(&table))
            })
            .cloned()
            .ok_or_else(|| CoreError::Query(format!("Object not found: {name}")))?;
        let columns = self.describe_table(&table_ref).await?;
        Ok(ObjectDetails {
            schema: table_ref.schema.clone().unwrap_or_default(),
            name: table_ref.name.clone(),
            kind: table_ref.kind.clone(),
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
        let read_only = sql_guard::enforce_dialect(&request, self.read_only, Dialect::Snowflake)?;
        if !request.params.is_empty() {
            return Err(CoreError::Unsupported(
                "parameters are not supported by the Snowflake provider",
            ));
        }
        let sql = request.sql.trim();
        validate_single_statement(sql)?;
        if !sql_guard::is_read_only_dialect(sql, Dialect::Snowflake) {
            ensure_writable(read_only)?;
        }
        let max_rows = request
            .max_rows
            .unwrap_or(DEFAULT_MAX_ROWS)
            .min(MAX_ROWS_LIMIT);
        let timeout = request.timeout.unwrap_or(DEFAULT_STATEMENT_TIMEOUT);
        let decoded = self
            .run_statement(sql, max_rows, timeout, request.cancel.as_ref())
            .await?;
        let mut result = TabularResult::new(decoded.columns, decoded.rows);
        result.truncated = decoded.truncated;
        Ok(result)
    }

    fn preview_sql(&self, table: &TableRef, limit: usize) -> String {
        select_preview_dialect(table, limit, Dialect::Snowflake)
    }
}

fn validate_single_statement(sql: &str) -> CoreResult<()> {
    let bytes = sql.as_bytes();
    let mut index = 0usize;
    let mut statements = 0usize;
    let mut has_code = false;
    while index < bytes.len() {
        if let Some(span) = scan_snowflake_span(bytes, index) {
            if !span.closed || span.ambiguous {
                return Err(CoreError::Query(
                    "SQL contains an unterminated or ambiguous lexical region".to_string(),
                ));
            }
            if span.kind != SnowflakeSpanKind::Comment {
                has_code = true;
            }
            index = span.end;
            continue;
        }
        match bytes[index] {
            b';' => {
                if has_code {
                    statements += 1;
                    has_code = false;
                }
            }
            byte if byte.is_ascii_whitespace() => {}
            _ => has_code = true,
        }
        index += 1;
    }
    if has_code {
        statements += 1;
    }
    if statements == 0 {
        return Err(CoreError::Query("SQL is empty".to_string()));
    }
    if statements > 1 {
        return Err(CoreError::Query(
            "Snowflake statements must be submitted one at a time".to_string(),
        ));
    }
    Ok(())
}

/// Factory registering the Snowflake provider.
#[derive(Debug, Default, Clone, Copy)]
pub struct SnowflakeProviderFactory;

#[async_trait]
impl ProviderFactory for SnowflakeProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Snowflake
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::Snowflake
            && matches!(
                &profile.auth,
                AuthMethod::Credentials { .. } | AuthMethod::ApiToken { .. }
            )
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let config = SnowflakeConfig::from_profile(profile, secrets.as_ref())?;
        let provider = SnowflakeProvider::open(profile.id, profile.read_only, config)?;
        Ok(Arc::new(provider))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_statement_validation_ignores_literals_comments_and_trailing_semicolon() {
        assert!(validate_single_statement("SELECT ';' -- ;\n").is_ok());
        assert!(validate_single_statement("SELECT $$;$$\n;").is_ok());
        assert!(validate_single_statement("SELECT 1; SELECT 2").is_err());
        assert!(validate_single_statement("  -- only a comment\n").is_err());
        assert!(validate_single_statement("SELECT 'unterminated").is_err());
    }

    async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = stream.read(&mut buffer).await.unwrap_or(0);
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            let Some(head_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&bytes[..head_end]).to_string();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            let total = head_end + 4 + content_length;
            while bytes.len() < total {
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..read]);
            }
            break;
        }
        String::from_utf8_lossy(&bytes).to_string()
    }

    #[tokio::test]
    async fn statement_flow_polls_and_pages_with_a_partition() {
        use tokio::io::AsyncWriteExt;

        let responses = vec![
            ("202 Accepted", r#"{"statementHandle":"h-1"}"#.to_string()),
            (
                "200 OK",
                r#"{"statementHandle":"h-1","resultSetMetaData":{"rowType":[{"name":"N","type":"fixed"}],"partitionInfo":[{},{}]},"data":[["1"]]}"#.to_string(),
            ),
            (
                "200 OK",
                r#"{"resultSetMetaData":{"rowType":[{"name":"N","type":"fixed"}],"partitionInfo":[{},{}]},"data":[["2"]]}"#.to_string(),
            ),
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                seen.push(read_request(&mut stream).await);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            seen
        });

        let config = SnowflakeConfig {
            base_url: format!("http://{address}"),
            host_header: address.to_string(),
            account: "myorg-myaccount".to_string(),
            database: Some("ANALYTICS".to_string()),
            auth: Arc::new(crate::auth::SnowflakeAuth::Token(Arc::new(
                crate::auth::TokenAuth::new("ver:1-hint:example-token".to_string()),
            ))),
            danger_accept_invalid_certs: false,
        };
        let provider = SnowflakeProvider::open(Uuid::new_v4(), true, config).unwrap();
        let result = provider
            .execute(QueryRequest::new("SELECT N FROM T").with_read_only(true))
            .await
            .unwrap();
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0][0], CellValue::Int(1));
        assert_eq!(result.rows[1][0], CellValue::Int(2));

        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen[0].starts_with("POST /api/v2/statements "));
        assert!(seen[0].contains("\"MULTI_STATEMENT_COUNT\":1"));
        assert!(seen[0].contains("\"database\":\"ANALYTICS\""));
        assert!(
            seen[0].contains("x-snowflake-authorization-token-type: PROGRAMMATIC_ACCESS_TOKEN")
        );
        assert!(seen[1].starts_with("GET /api/v2/statements/h-1 "));
        assert!(seen[2].starts_with("GET /api/v2/statements/h-1?partition=1 "));
    }

    #[tokio::test]
    async fn cancellation_posts_to_the_cancel_endpoint() {
        use tokio::io::AsyncWriteExt;

        let responses = vec![
            ("202 Accepted", r#"{"statementHandle":"h-2"}"#.to_string()),
            ("202 Accepted", r#"{"statementHandle":"h-2"}"#.to_string()),
            ("200 OK", r#"{"message":"Statement cancelled"}"#.to_string()),
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                seen.push(read_request(&mut stream).await);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            seen
        });

        let config = SnowflakeConfig {
            base_url: format!("http://{address}"),
            host_header: address.to_string(),
            account: "myorg-myaccount".to_string(),
            database: None,
            auth: Arc::new(crate::auth::SnowflakeAuth::Token(Arc::new(
                crate::auth::TokenAuth::new("ver:1-hint:example-token".to_string()),
            ))),
            danger_accept_invalid_certs: false,
        };
        let provider = SnowflakeProvider::open(Uuid::new_v4(), true, config).unwrap();
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let error = provider
            .execute(
                QueryRequest::new("SELECT N FROM T")
                    .with_read_only(true)
                    .with_cancel(cancel),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, CoreError::Cancelled));
        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen[2].starts_with("POST /api/v2/statements/h-2/cancel "));
    }

    #[test]
    fn response_helpers_extract_handles_and_partitions() {
        let value = json!({
            "statementHandle": "h-1",
            "resultSetMetaData": { "partitionInfo": [{}, {}] }
        });
        assert!(is_complete(&value));
        assert_eq!(handle_of(&value), Some("h-1".to_string()));
        assert_eq!(partition_count(&value), 2);
        assert!(!is_complete(&json!({"statementHandle": "h-1"})));
    }
}
