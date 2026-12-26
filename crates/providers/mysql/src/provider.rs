//! `mysql_async` backed [`SqlProvider`] implementation.
//!
//! The provider keeps an eager catalog connection (`meta`) and one lazily opened execution
//! connection per session (`exec`), each serialized behind its own mutex.
//!
//! Read-only mode is enforced twice. The SQL guard runs before any I/O and only lets statements
//! through that start with a reading keyword. The server then rejects data changes because the
//! statement runs in a `READ ONLY` transaction that is always rolled back. MariaDB still accepts
//! DDL in such a transaction, so the server also has to confirm that it sees a single statement:
//! nothing can hide behind the one the guard approved. A read-only request on a writable
//! connection gets its own connection, since starting a transaction would commit the one the user
//! may have open.

use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use kestrel_core::mysql_lex::{MySqlSpanKind, scan_mysql_span};
use kestrel_core::sql_guard::{self, Dialect};
use kestrel_core::{
    AuthMethod, CancellationToken, ColumnMeta, ConnectionProfile, ConnectionProvider, CoreError,
    CoreResult, Editability, ProviderFactory, QueryRequest, SecretStore, ServiceKind, SqlProvider,
    TableRef, TabularResult, quote_mysql_ident, select_preview_dialect,
};
use mysql_async::prelude::{FromValue, Queryable as _};
use mysql_async::{Conn, Error, Row, Value};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::config::{MySqlConfig, build_config};
use crate::conn::{self, ER_QUERY_INTERRUPTED, ER_UNSUPPORTED_PS, map_mysql_error};
use crate::decode::{column_meta, decode_row};
use crate::metadata;

/// Hard upper bound for requested row limits.
pub const MAX_ROWS_LIMIT: usize = 100_000;

/// Deadline for catalog and connectivity queries.
const META_TIMEOUT: Duration = Duration::from_secs(15);

/// Time a stopped query gets to return before its connection is given up.
const CANCEL_GRACE: Duration = Duration::from_secs(5);

type Slot = Mutex<Option<Conn>>;

/// State shared by the base provider and every per-tab execution session it opens.
struct Shared {
    id: Uuid,
    read_only: bool,
    config: MySqlConfig,
    /// Cancelled by `disconnect()`, which also stops running queries.
    closed: CancellationToken,
    meta: Slot,
    sessions: std::sync::Mutex<Vec<Weak<Slot>>>,
}

impl Shared {
    /// Creates the execution slot of a new session.
    fn new_slot(&self) -> Arc<Slot> {
        let slot = Arc::new(Mutex::new(None));
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions.retain(|session| session.strong_count() > 0);
        sessions.push(Arc::downgrade(&slot));
        slot
    }

    fn live_slots(&self) -> Vec<Arc<Slot>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }
}

/// MySQL and MariaDB connection provider.
pub struct MySqlProvider {
    shared: Arc<Shared>,
    exec: Arc<Slot>,
}

impl MySqlProvider {
    /// Opens a provider and connects eagerly so configuration errors surface immediately.
    ///
    /// Without a configured database the first one the account can see is used, because catalog
    /// queries and unqualified table names need a current database.
    pub async fn open(config: MySqlConfig, id: Uuid, read_only: bool) -> CoreResult<Self> {
        let mut meta = conn::connect(&config, read_only).await?;
        let config = if config.database().is_some() {
            config
        } else {
            let rows = catalog_query(&mut meta, metadata::LIST_DATABASES, Vec::new())
                .await?
                .map_err(map_mysql_error)?;
            match rows.first() {
                Some(row) => {
                    let database: String = column(row, 0)?;
                    let sql = format!("USE {}", quote_mysql_ident(&database));
                    meta.query_drop(sql).await.map_err(map_mysql_error)?;
                    config.with_database(&database)
                }
                None => config,
            }
        };

        let shared = Arc::new(Shared {
            id,
            read_only,
            config,
            closed: CancellationToken::new(),
            meta: Mutex::new(Some(meta)),
            sessions: std::sync::Mutex::new(Vec::new()),
        });
        let exec = shared.new_slot();
        Ok(Self { shared, exec })
    }

    fn ensure_open(&self) -> CoreResult<()> {
        if self.shared.closed.is_cancelled() {
            return Err(disconnected());
        }
        Ok(())
    }

    /// Runs a query on the catalog connection.
    ///
    /// Servers close idle connections, so a failure on a reused one is retried on a new one.
    async fn meta_query(&self, sql: &str, params: Vec<Value>) -> CoreResult<Vec<Row>> {
        let mut guard = self.shared.meta.lock().await;
        loop {
            self.ensure_open()?;
            let (mut client, reused) = match guard.take() {
                Some(client) => (client, true),
                None => (
                    conn::connect(&self.shared.config, self.shared.read_only).await?,
                    false,
                ),
            };
            match catalog_query(&mut client, sql, params.clone())
                .await?
                .map_err(map_mysql_error)
            {
                Err(CoreError::Connection(_)) if reused => {
                    tracing::debug!("the MySQL catalog connection was lost, reconnecting");
                }
                Err(err @ CoreError::Connection(_)) => return Err(err),
                result => {
                    *guard = Some(client);
                    return result;
                }
            }
        }
    }

    /// Resolves once the request has to stop, with the error to report.
    async fn interrupted(&self, request: &QueryRequest) -> CoreError {
        let cancelled = async {
            match &request.cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let timed_out = async {
            match request.timeout {
                Some(limit) => tokio::time::sleep(limit).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = cancelled => CoreError::Cancelled,
            () = self.shared.closed.cancelled() => disconnected(),
            () = timed_out => CoreError::Timeout,
        }
    }
}

#[async_trait]
impl ConnectionProvider for MySqlProvider {
    fn id(&self) -> Uuid {
        self.shared.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::MySql
    }

    fn read_only(&self) -> bool {
        self.shared.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        self.meta_query("SELECT 1", Vec::new()).await.map(|_| ())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        self.shared.closed.cancel();
        for slot in self.shared.live_slots() {
            // A running query notices the cancelled token and releases the slot shortly.
            if let Some(client) = slot.lock().await.take() {
                conn::close(client).await;
            }
        }
        if let Some(client) = self.shared.meta.lock().await.take() {
            conn::close(client).await;
        }
        Ok(())
    }

    fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(self)
    }
}

#[async_trait]
impl SqlProvider for MySqlProvider {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        self.meta_query(metadata::LIST_DATABASES, Vec::new())
            .await?
            .iter()
            .map(|row| column(row, 0))
            .collect()
    }

    fn open_session(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(Arc::new(Self {
            shared: Arc::clone(&self.shared),
            exec: self.shared.new_slot(),
        }))
    }

    /// Lists the tables of `schema`, which is a database in MySQL.
    ///
    /// The returned references carry no schema: a connection works in one database.
    async fn list_tables(&self, schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
        self.meta_query(metadata::LIST_TABLES, vec![schema.into()])
            .await?
            .iter()
            .map(|row| {
                let table_type: String = column(row, 1)?;
                Ok(TableRef {
                    schema: None,
                    name: column(row, 0)?,
                    kind: metadata::table_kind(&table_type).to_string(),
                    row_estimate: column(row, 2)?,
                })
            })
            .collect()
    }

    async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
        let params = vec![table.schema.as_deref().into(), table.name.as_str().into()];
        self.meta_query(metadata::DESCRIBE_TABLE, params)
            .await?
            .iter()
            .map(|row| {
                let nullable: String = column(row, 2)?;
                Ok(ColumnMeta {
                    name: column(row, 0)?,
                    type_name: Some(column(row, 1)?),
                    nullable: Some(nullable == "YES"),
                })
            })
            .collect()
    }

    async fn execute(&self, request: QueryRequest) -> CoreResult<TabularResult> {
        self.ensure_open()?;
        if request
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(CoreError::Cancelled);
        }

        // Layer 1: reject write SQL before opening a connection or touching the network.
        let read_only =
            sql_guard::enforce_dialect(&request, self.shared.read_only, Dialect::MySql)?;
        if !request.params.is_empty() {
            return Err(CoreError::Unsupported(
                "parameters are not supported by the MySQL provider",
            ));
        }
        let sql = executable_text(&request.sql);
        if sql.is_empty() {
            return Ok(TabularResult::empty());
        }
        let max_rows = request
            .max_rows
            .map_or(MAX_ROWS_LIMIT, |limit| limit.min(MAX_ROWS_LIMIT));

        let interrupted = self.interrupted(&request);
        tokio::pin!(interrupted);

        // A one-off read-only request must not touch the session's open transaction.
        let one_off = read_only && !self.shared.read_only;
        let mut slot = None;
        let mut client = {
            let acquire = async {
                if one_off {
                    return conn::connect(&self.shared.config, true).await;
                }
                let guard = slot.insert(self.exec.lock().await);
                match guard.take() {
                    Some(client) => Ok(client),
                    None => conn::connect(&self.shared.config, read_only).await,
                }
            };
            tokio::select! {
                client = acquire => client?,
                err = &mut interrupted => return Err(err),
            }
        };

        let id = client.id();
        let (outcome, reusable) = {
            let run = run_statement(&mut client, sql, read_only, max_rows);
            tokio::pin!(run);
            tokio::select! {
                result = &mut run => result,
                err = &mut interrupted => {
                    let stop = async {
                        conn::kill_query(&self.shared.config, id).await?;
                        tokio::time::timeout(CANCEL_GRACE, &mut run)
                            .await
                            .map_err(|_| CoreError::Timeout)
                    };
                    let reusable = match stop.await {
                        Ok((_, reusable)) => reusable,
                        Err(stop_err) => {
                            tracing::warn!("could not stop a MySQL query cleanly: {stop_err}");
                            false
                        }
                    };
                    (Err(err), reusable)
                }
            }
        };

        // The kill request may have arrived just after the statement ended. This absorbs it so it
        // cannot stop the next statement.
        let interrupted = matches!(
            outcome,
            Err(CoreError::Cancelled | CoreError::Timeout | CoreError::Connection(_))
        );
        let reusable = reusable && (!interrupted || settle(&mut client, "DO 0").await);

        match slot {
            Some(mut guard) if reusable => *guard = Some(client),
            _ if reusable => conn::close(client).await,
            _ => drop(client),
        }

        outcome.map(|mut result| {
            if request.resolve_edit_target {
                result.editability = Editability::Unavailable(
                    "inline editing is not available for MySQL yet".to_string(),
                );
            }
            result
        })
    }

    fn preview_sql(&self, table: &TableRef, limit: usize) -> String {
        select_preview_dialect(table, limit, Dialect::MySql)
    }
}

/// Factory registered for [`ServiceKind::MySql`].
#[derive(Debug, Default, Clone, Copy)]
pub struct MySqlProviderFactory;

#[async_trait]
impl ProviderFactory for MySqlProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::MySql
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::MySql && matches!(profile.auth, AuthMethod::Credentials { .. })
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let config = build_config(profile, secrets.as_ref())?;
        let provider = MySqlProvider::open(config, profile.id, profile.read_only).await?;
        Ok(Arc::new(provider))
    }
}

fn disconnected() -> CoreError {
    CoreError::Connection("disconnected".to_string())
}

/// Runs one parameterized catalog query. The outer error is a timeout.
async fn catalog_query(
    client: &mut Conn,
    sql: &str,
    params: Vec<Value>,
) -> CoreResult<mysql_async::Result<Vec<Row>>> {
    tokio::time::timeout(META_TIMEOUT, client.exec(sql, params))
        .await
        .map_err(|_| CoreError::Timeout)
}

/// Reads one catalog value.
fn column<T: FromValue>(row: &Row, index: usize) -> CoreResult<T> {
    row.get_opt(index)
        .and_then(Result::ok)
        .ok_or_else(|| CoreError::Query(format!("unexpected catalog value in column {index}")))
}

/// Runs one console statement and restores the session settings it needed.
///
/// The flag tells whether the connection is still in a known state and may be reused.
async fn run_statement(
    client: &mut Conn,
    sql: &str,
    read_only: bool,
    max_rows: usize,
) -> (CoreResult<TabularResult>, bool) {
    let previous_limit = if wants_server_limit(sql, read_only) {
        match lower_select_limit(client, max_rows as u64 + 1).await {
            Ok(previous) => previous,
            Err(err) => return (Err(map_mysql_error(err)), false),
        }
    } else {
        None
    };

    let result = async {
        if read_only {
            begin_read_only(client, sql).await?;
        }
        collect(client, sql, max_rows).await
    }
    .await;

    let mut reusable = !matches!(&result, Err(err) if err.is_fatal());
    if reusable && read_only {
        reusable = settle(client, "ROLLBACK").await;
    }
    if reusable && let Some(limit) = previous_limit {
        reusable = settle(client, &format!("SET SESSION sql_select_limit = {limit}")).await;
    }

    let outcome = result.map_err(map_mysql_error);
    let reusable = reusable && !matches!(outcome, Err(CoreError::Connection(_)));
    (outcome, reusable)
}

/// Lowers `sql_select_limit` to `limit` and returns the previous value when it was changed.
///
/// A smaller limit the user chose is kept. The values are compared here because MySQL 5.6
/// evaluates `LEAST(@@sql_select_limit, n)` as 0, which would silently hide every row.
async fn lower_select_limit(client: &mut Conn, limit: u64) -> mysql_async::Result<Option<u64>> {
    let previous: Option<u64> = client
        .query_first("SELECT @@SESSION.sql_select_limit")
        .await?;
    if previous.is_some_and(|previous| previous <= limit) {
        return Ok(None);
    }
    client
        .query_drop(format!("SET SESSION sql_select_limit = {limit}"))
        .await?;
    Ok(previous)
}

/// Layer 2 of read-only mode: opens a read-only transaction and lets the server parse `sql`.
///
/// `PREPARE` accepts exactly one statement and does not run it. The text travels as a hexadecimal
/// literal, so no quoting rule applies to it.
async fn begin_read_only(client: &mut Conn, sql: &str) -> mysql_async::Result<()> {
    let hex: String = sql.bytes().map(|byte| format!("{byte:02x}")).collect();
    let script = format!(
        "START TRANSACTION READ ONLY; \
         SET @kestrel_statement = CONVERT(0x{hex} USING utf8mb4); \
         PREPARE kestrel_statement FROM @kestrel_statement; \
         DEALLOCATE PREPARE kestrel_statement"
    );
    match client.query_drop(script).await {
        // A single statement, but of a kind that cannot be prepared, such as some `SHOW` forms.
        Err(Error::Server(err)) if err.code == ER_UNSUPPORTED_PS => Ok(()),
        result => result,
    }
}

/// Whether the server should stop after the row limit.
///
/// Extra rows are always dropped on arrival; this only avoids sending them. It costs extra
/// statements, which reset `ROW_COUNT()` and `SHOW WARNINGS`, so it is limited to reads that name
/// a table.
fn wants_server_limit(sql: &str, read_only: bool) -> bool {
    let upper = sql.to_ascii_uppercase();
    (upper.contains("FROM") || upper.contains("TABLE"))
        && (read_only || sql_guard::is_read_only_dialect(sql, Dialect::MySql))
}

/// Runs a cleanup statement, once more if a late `KILL QUERY` hit it.
async fn settle(client: &mut Conn, sql: &str) -> bool {
    let mut result = client.query_drop(sql).await;
    if matches!(&result, Err(Error::Server(err)) if err.code == ER_QUERY_INTERRUPTED) {
        result = client.query_drop(sql).await;
    }
    if let Err(err) = &result {
        tracing::debug!("could not restore the MySQL session: {err}");
    }
    result.is_ok()
}

/// Collects the first result set with columns and drains the rest.
async fn collect(
    client: &mut Conn,
    sql: &str,
    max_rows: usize,
) -> mysql_async::Result<TabularResult> {
    let mut response = client.query_iter(sql).await?;
    let mut first: Option<TabularResult> = None;
    let mut affected = 0;

    while let Some(columns) = response.columns() {
        if columns.is_empty() {
            affected += response.affected_rows();
            response.next().await?;
            continue;
        }
        let mut result = TabularResult::new(columns.iter().map(column_meta).collect(), Vec::new());
        while let Some(row) = response.next().await? {
            if first.is_some() {
                continue;
            }
            if result.rows.len() < max_rows {
                result.rows.push(decode_row(row));
            } else {
                result.truncated = true;
            }
        }
        first.get_or_insert(result);
    }
    // The driver keeps an error of a later statement for the next call on the connection.
    response.drop_result().await?;

    Ok(first.unwrap_or_else(|| TabularResult {
        rows_affected: Some(affected),
        ..TabularResult::empty()
    }))
}

/// Cuts trailing comments, semicolons and whitespace; empty when `sql` contains no code.
///
/// The server rejects a comment after the last `;` as an empty query.
fn executable_text(sql: &str) -> &str {
    let bytes = sql.as_bytes();
    let mut index = 0;
    let mut end = 0;
    while index < bytes.len() {
        match scan_mysql_span(bytes, index) {
            Some(span) => {
                index = span.end;
                if span.kind != MySqlSpanKind::Comment || !span.closed {
                    end = index;
                }
            }
            None => {
                if !bytes[index].is_ascii_whitespace() && bytes[index] != b';' {
                    end = index + 1;
                }
                index += 1;
            }
        }
    }
    &sql[..end]
}

#[cfg(test)]
mod tests {
    use kestrel_core::{Environment, SecretKey};

    use super::*;

    #[test]
    fn trailing_noise_is_cut() {
        assert_eq!(executable_text(" \n-- note\n; /* x */ # y"), "");
        assert_eq!(executable_text("SELECT 1; -- done"), "SELECT 1");
        assert_eq!(executable_text("SELECT 1;\n\n"), "SELECT 1");
        assert_eq!(
            executable_text("-- a\nSELECT 1; SELECT ';' ; # b"),
            "-- a\nSELECT 1; SELECT ';'"
        );
        assert_eq!(executable_text("SELECT 'ş'"), "SELECT 'ş'");
        assert_eq!(executable_text("SELECT ş -- ş"), "SELECT ş");
        // Executed by the server, so it counts as code.
        assert_eq!(executable_text("/*! SELECT 1 */ ;"), "/*! SELECT 1 */");
        // Left for the server to report.
        assert_eq!(executable_text("SELECT 1 /* open"), "SELECT 1 /* open");
    }

    #[test]
    fn server_limit_is_only_used_for_table_reads() {
        assert!(wants_server_limit("select * from t", false));
        assert!(wants_server_limit("TABLE t", false));
        assert!(!wants_server_limit("SELECT ROW_COUNT()", false));
        assert!(!wants_server_limit("SHOW WARNINGS", false));
        assert!(!wants_server_limit("DELETE FROM t", false));
        assert!(!wants_server_limit("INSERT INTO t SELECT * FROM u", false));
    }

    #[test]
    fn factory_accepts_mysql_credentials_profiles_only() {
        let factory = MySqlProviderFactory;
        assert_eq!(factory.kind(), ServiceKind::MySql);
        let mut profile = ConnectionProfile::new(
            "shop",
            ServiceKind::MySql,
            Environment::Dev,
            "localhost",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        assert!(factory.supports(&profile));
        profile.auth = AuthMethod::WindowsAuth;
        assert!(!factory.supports(&profile));
    }

    /// Bypasses the SQL guard to prove that the server refuses writes on its own.
    #[tokio::test]
    #[ignore = "requires KESTREL_MYSQL_URL"]
    async fn server_rejects_writes_that_slip_past_the_guard() {
        let Ok(url) = std::env::var("KESTREL_MYSQL_URL") else {
            eprintln!("skipping: KESTREL_MYSQL_URL is not set");
            return;
        };
        let opts = mysql_async::Opts::from_url(&url).expect("valid URL");
        let mut writer = Conn::new(opts.clone()).await.expect("connect");
        let table = format!("guard_{}", Uuid::new_v4().simple());
        writer
            .query_drop(format!("CREATE TABLE {table} (id INT)"))
            .await
            .expect("create table");

        // Once with the session default of read-only connections, once with only the transaction.
        for session_default in [true, false] {
            let mut client = Conn::new(opts.clone()).await.expect("connect");
            if session_default {
                client
                    .query_drop("SET SESSION TRANSACTION READ ONLY")
                    .await
                    .expect("read-only session");
            }
            for sql in [
                format!("INSERT INTO {table} VALUES (1)"),
                format!("DELETE FROM {table}"),
                format!("SELECT 1; INSERT INTO {table} VALUES (1)"),
                format!("SELECT 1; DROP TABLE {table}"),
                format!("SELECT * FROM {table}; ALTER TABLE {table} ADD COLUMN other INT"),
            ] {
                let (outcome, reusable) = run_statement(&mut client, &sql, true, 10).await;
                assert!(outcome.is_err(), "`{sql}` returned {outcome:?}");
                assert!(reusable);
            }
            let read = format!("SELECT 'it''s \\\\ ş', COUNT(*) FROM {table}");
            let (outcome, _) = run_statement(&mut client, &read, true, 10).await;
            assert_eq!(outcome.expect("read").row_count(), 1);
        }

        let rows: Option<u64> = writer
            .query_first(format!("SELECT COUNT(*) FROM {table}"))
            .await
            .expect("count");
        assert_eq!(rows, Some(0));
        writer
            .query_drop(format!("DROP TABLE {table}"))
            .await
            .expect("drop table");
    }
}
