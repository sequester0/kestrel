//! `tokio-postgres` backed [`SqlProvider`] implementation.
//!
//! The provider keeps a catalog connection (`meta`) plus one lazily opened execution connection
//! per session (`exec`). `meta` is opened eagerly and serves `test_connection` and catalog queries
//! with a short timeout; each session's `exec` is serialized behind its own mutex, reconnects
//! transparently when it dies, and is closed by `disconnect` or when its session is dropped.
//! Read-only mode is enforced twice: the string guard runs before any I/O and, when active, the
//! query itself runs in a `READ ONLY` transaction.

use std::collections::HashMap;
use std::error::Error;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt as _;
use kestrel_core::{
    AdminObject, AdminObjectKind, AdminObjectList, AuthMethod, CellValue, ColumnMeta,
    ConnectionProfile, ConnectionProvider, CoreError, CoreResult, DiagramSchema, DiagramScope,
    Dialect, EditBatch, EditColumn, EditOutcome, EditTarget, Editability, ExecutionPlan,
    ExplainMode, ExplainRequest, ObjectDetails, PasswordSql, PlanFormat, ProviderFactory,
    QueryRequest, RoleChange, RoleDetails, RoleFieldError, RoutineRef, SecretStore, SequenceRef,
    ServiceKind, SqlAdminProvider, SqlProvider, TableId, TableRef, TabularResult,
    TlsMode as ProfileTlsMode, ValueClass, build_update, ensure_explainable, ensure_writable,
    parse_object_name, parse_postgres_plan, quote_ident, raw_only_plan, role_change_sql,
    single_table_select, sql_guard, validate_batch, validate_role_change,
};
use postgres_types::private::BytesMut;
use postgres_types::{Format, IsNull, ToSql, Type};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_postgres::config::Config;
use tokio_postgres::{CancelToken, Client, NoTls, Row, SimpleQueryMessage, Statement};
use uuid::Uuid;

use crate::config::{DEFAULT_DATABASE, build_config};
use crate::decode::{RawValue, decode};
use crate::diagram;
use crate::metadata;
use crate::object_info;
use crate::sql_admin;
use crate::tls;

/// Row limit applied when a request does not specify one.
pub const DEFAULT_MAX_ROWS: usize = 5_000;

/// Hard upper bound for requested row limits.
pub const MAX_ROWS_LIMIT: usize = 100_000;

/// Deadline for catalog and connectivity queries.
const META_TIMEOUT: Duration = Duration::from_secs(15);

/// Overall deadline for resolving inline-edit metadata after a successful query.
const EDIT_META_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a cancelled query may take to drain before the connection is discarded.
const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Overall deadline for applying an inline edit batch and committing it.
const EDIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default overall deadline for an execution-plan request without an explicit timeout.
const EXPLAIN_TIMEOUT: Duration = Duration::from_secs(60);

/// Provenance of one result column, captured from a prepared statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ColumnProvenance {
    table_oid: Option<u32>,
    column_id: Option<i16>,
}

/// Result of a statement together with its column provenance when available.
struct StatementOutcome {
    result: TabularResult,
    provenance: Option<Vec<ColumnProvenance>>,
    /// Whether the statement ran inside a transaction already open on the connection.
    in_transaction: bool,
}

/// TLS setup for the provider.
#[derive(Clone)]
enum TlsSetup {
    /// Plaintext connection.
    None,
    /// rustls with the ring crypto backend.
    Rustls(tokio_postgres_rustls::MakeRustlsConnect),
}

impl TlsSetup {
    fn for_mode(mode: ProfileTlsMode) -> CoreResult<Self> {
        match mode {
            ProfileTlsMode::Disable => Ok(Self::None),
            ProfileTlsMode::Prefer => match tls::make_connector(mode) {
                Ok(Some(connector)) => Ok(Self::Rustls(connector)),
                Ok(None) => Ok(Self::None),
                Err(err) => {
                    tracing::warn!(
                        "falling back to a plaintext PostgreSQL connection because TLS setup \
                         failed: {err}"
                    );
                    Ok(Self::None)
                }
            },
            ProfileTlsMode::Require | ProfileTlsMode::VerifyFull => {
                let connector = tls::make_connector(mode)?.ok_or_else(|| {
                    CoreError::Internal(format!("{mode:?} must build a TLS connector"))
                })?;
                Ok(Self::Rustls(connector))
            }
        }
    }
}

/// A client together with its connection driver task and cancellation token.
struct PgConn {
    client: Client,
    cancel: CancelToken,
    driver: JoinHandle<()>,
}

impl PgConn {
    async fn connect(config: &Config, tls: &TlsSetup) -> CoreResult<Self> {
        match tls {
            TlsSetup::None => {
                let (client, connection) = config.connect(NoTls).await.map_err(map_pg_error)?;
                Ok(Self::spawn(client, connection))
            }
            TlsSetup::Rustls(make) => {
                let (client, connection) =
                    config.connect(make.clone()).await.map_err(map_pg_error)?;
                Ok(Self::spawn(client, connection))
            }
        }
    }

    fn spawn<F>(client: Client, connection: F) -> Self
    where
        F: Future<Output = Result<(), tokio_postgres::Error>> + Send + 'static,
    {
        let cancel = client.cancel_token();
        let driver = tokio::spawn(async move {
            if let Err(err) = connection.await {
                tracing::debug!("PostgreSQL connection driver stopped: {err}");
            }
        });
        Self {
            client,
            cancel,
            driver,
        }
    }
}

impl Drop for PgConn {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

/// State shared by the base provider and every per-tab execution session it opens.
struct Shared {
    id: Uuid,
    read_only: bool,
    closed: AtomicBool,
    config: Config,
    tls: TlsSetup,
    meta: Mutex<Option<PgConn>>,
    sessions: std::sync::Mutex<Vec<Weak<Mutex<Option<PgConn>>>>>,
}

impl Shared {
    fn register_session(&self, slot: &Arc<Mutex<Option<PgConn>>>) {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions.retain(|session| session.strong_count() > 0);
        sessions.push(Arc::downgrade(slot));
    }

    fn live_sessions(&self) -> Vec<Arc<Mutex<Option<PgConn>>>> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions.retain(|session| session.strong_count() > 0);
        sessions.iter().filter_map(Weak::upgrade).collect()
    }
}

/// PostgreSQL connection provider.
pub struct PostgresProvider {
    shared: Arc<Shared>,
    exec: Arc<Mutex<Option<PgConn>>>,
}

impl PostgresProvider {
    async fn open(config: Config, id: Uuid, read_only: bool, tls: TlsSetup) -> CoreResult<Self> {
        let meta = PgConn::connect(&config, &tls).await?;
        let shared = Arc::new(Shared {
            id,
            read_only,
            closed: AtomicBool::new(false),
            config,
            tls,
            meta: Mutex::new(Some(meta)),
            sessions: std::sync::Mutex::new(Vec::new()),
        });
        let exec = Arc::new(Mutex::new(None));
        shared.register_session(&exec);
        Ok(Self { shared, exec })
    }

    fn new_session(self: &Arc<Self>) -> Arc<Self> {
        let exec = Arc::new(Mutex::new(None));
        self.shared.register_session(&exec);
        Arc::new(Self {
            shared: Arc::clone(&self.shared),
            exec,
        })
    }

    /// Opens a provider from an already built `tokio-postgres` configuration.
    ///
    /// This constructor exists for integration tests and tooling that resolves credentials
    /// itself; [`PostgresProviderFactory`] is the production entry point.
    pub async fn connect_with_config(config: Config, read_only: bool) -> CoreResult<Self> {
        Self::connect_with_config_mode(config, read_only, ProfileTlsMode::Prefer).await
    }

    /// Opens a provider using an explicit profile TLS mode.
    ///
    /// [`Self::connect_with_config`] defaults to [`ProfileTlsMode::Prefer`]; this variant lets
    /// integration tests and tooling exercise `Disable`, `Require` and `VerifyFull`.
    pub async fn connect_with_config_mode(
        config: Config,
        read_only: bool,
        mode: ProfileTlsMode,
    ) -> CoreResult<Self> {
        Self::open(config, Uuid::new_v4(), read_only, TlsSetup::for_mode(mode)?).await
    }

    fn ensure_open(&self) -> CoreResult<()> {
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(CoreError::Connection("disconnected".to_string()));
        }
        Ok(())
    }

    async fn ensure_meta<'a>(&self, slot: &'a mut Option<PgConn>) -> CoreResult<&'a PgConn> {
        let alive = slot
            .as_ref()
            .is_some_and(|connection| !connection.client.is_closed());
        if !alive {
            *slot = None;
            *slot = Some(PgConn::connect(&self.shared.config, &self.shared.tls).await?);
        }
        slot.as_ref()
            .ok_or_else(|| CoreError::Internal("missing meta connection".to_string()))
    }

    async fn meta_query(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> CoreResult<Vec<Row>> {
        self.ensure_open()?;
        let mut guard = self.shared.meta.lock().await;
        self.ensure_open()?;
        let connection = self.ensure_meta(&mut guard).await?;
        tokio::time::timeout(META_TIMEOUT, connection.client.query(sql, params))
            .await
            .map_err(|_| CoreError::Timeout)?
            .map_err(map_pg_error)
    }

    async fn disconnect_inner(&self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        let sessions = self.shared.live_sessions();
        let mut busy = Vec::new();
        for slot in sessions {
            match slot.try_lock() {
                Ok(mut guard) => {
                    guard.take();
                }
                Err(_) => busy.push(Arc::clone(&slot)),
            };
        }
        *self.shared.meta.lock().await = None;
        for slot in busy {
            let mut guard = slot.lock().await;
            guard.take();
        }
    }

    async fn load_diagram_tables(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> CoreResult<DiagramSchema> {
        let rows = self.meta_query(sql, params).await?;
        let table_rows = rows
            .iter()
            .map(diagram::map_table_row)
            .collect::<CoreResult<Vec<_>>>()?;
        self.build_diagram(table_rows).await
    }

    async fn build_diagram(
        &self,
        mut table_rows: Vec<diagram::TableRow>,
    ) -> CoreResult<DiagramSchema> {
        let truncated = diagram::apply_table_limit(&mut table_rows);
        if table_rows.is_empty() {
            return Ok(DiagramSchema {
                tables: Vec::new(),
                relations: Vec::new(),
                truncated,
            });
        }

        let oids: Vec<u32> = table_rows.iter().map(|row| row.oid).collect();
        let params: [&(dyn ToSql + Sync); 1] = [&oids];
        let column_rows = self
            .meta_query(metadata::DIAGRAM_COLUMNS, &params)
            .await?
            .iter()
            .map(diagram::map_column_row)
            .collect::<CoreResult<Vec<_>>>()?;
        let relation_parts = self
            .meta_query(metadata::DIAGRAM_FOREIGN_KEYS, &params)
            .await?
            .iter()
            .map(diagram::map_relation_part)
            .collect::<CoreResult<Vec<_>>>()?;

        let mut schema = diagram::assemble_diagram(table_rows, column_rows, relation_parts);
        schema.truncated = truncated;
        Ok(schema)
    }

    async fn load_diagram_for_table(&self, table_id: TableId) -> CoreResult<DiagramSchema> {
        let quoted = if table_id.schema.is_empty() {
            quote_ident(&table_id.name)
        } else {
            format!(
                "{}.{}",
                quote_ident(&table_id.schema),
                quote_ident(&table_id.name)
            )
        };
        let resolved = self
            .meta_query(metadata::RESOLVE_OBJECT, &[&quoted])
            .await?;
        let oid: Option<u32> = match resolved.first() {
            Some(row) => row.try_get::<_, Option<u32>>("oid").map_err(map_pg_error)?,
            None => None,
        };
        let Some(oid) = oid else {
            return Err(CoreError::Query(format!("Object not found: {table_id}")));
        };

        let rows = self
            .meta_query(metadata::DIAGRAM_TABLES_FOCUS, &[&oid])
            .await?;
        let table_rows = rows
            .iter()
            .map(diagram::map_table_row)
            .collect::<CoreResult<Vec<_>>>()?;
        if table_rows.is_empty() {
            return Err(CoreError::Query(format!("Object not found: {table_id}")));
        }
        self.build_diagram(table_rows).await
    }
}

#[async_trait]
impl ConnectionProvider for PostgresProvider {
    fn id(&self) -> Uuid {
        self.shared.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Postgres
    }

    fn read_only(&self) -> bool {
        self.shared.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        self.ensure_open()?;
        let mut guard = self.shared.meta.lock().await;
        self.ensure_open()?;
        let connection = self.ensure_meta(&mut guard).await?;
        tokio::time::timeout(META_TIMEOUT, connection.client.simple_query("SELECT 1"))
            .await
            .map_err(|_| CoreError::Timeout)?
            .map_err(map_pg_error)?;
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        self.disconnect_inner().await;
        Ok(())
    }

    fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(self)
    }

    fn as_sql_admin(self: Arc<Self>) -> Option<Arc<dyn SqlAdminProvider>> {
        Some(self)
    }
}

#[async_trait]
impl SqlProvider for PostgresProvider {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        let rows = self.meta_query(metadata::LIST_DATABASES, &[]).await?;
        rows.into_iter()
            .map(|row| row.try_get::<_, String>(0).map_err(map_pg_error))
            .collect()
    }

    async fn list_tables(&self, schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
        let schema = schema.map(str::to_string);
        let params: [&(dyn ToSql + Sync); 1] = [&schema];
        let rows = self.meta_query(metadata::LIST_TABLES, &params).await?;

        rows.into_iter()
            .map(|row| {
                let schema_name: String = row.try_get("schema_name").map_err(map_pg_error)?;
                let relation_name: String = row.try_get("relation_name").map_err(map_pg_error)?;
                let relkind: String = row.try_get("relkind").map_err(map_pg_error)?;
                let estimate: Option<f64> = row.try_get("row_estimate").map_err(map_pg_error)?;
                Ok(TableRef {
                    schema: Some(schema_name),
                    name: relation_name,
                    kind: metadata::relkind_label(&relkind).to_string(),
                    row_estimate: estimate.and_then(object_info::row_estimate_from_reltuples),
                })
            })
            .collect()
    }

    async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
        let schema = table.schema.clone();
        let params: [&(dyn ToSql + Sync); 2] = [&schema, &table.name];
        let rows = self.meta_query(metadata::DESCRIBE_TABLE, &params).await?;

        rows.into_iter()
            .map(|row| {
                let name: String = row.try_get("column_name").map_err(map_pg_error)?;
                let type_name: String = row.try_get("type_name").map_err(map_pg_error)?;
                let nullable: bool = row.try_get("nullable").map_err(map_pg_error)?;
                Ok(ColumnMeta {
                    name,
                    type_name: Some(type_name),
                    nullable: Some(nullable),
                })
            })
            .collect()
    }

    async fn describe_object(&self, name: &str) -> CoreResult<ObjectDetails> {
        let quoted = quote_object_name(name)?;
        let resolved = self
            .meta_query(metadata::RESOLVE_OBJECT, &[&quoted])
            .await?;
        let oid: Option<u32> = match resolved.first() {
            Some(row) => row.try_get::<_, Option<u32>>("oid").map_err(map_pg_error)?,
            None => None,
        };
        let Some(oid) = oid else {
            return Err(CoreError::Query(format!("Object not found: {name}")));
        };

        let header_rows = self.meta_query(metadata::OBJECT_HEADER, &[&oid]).await?;
        let Some(header_row) = header_rows.first() else {
            return Err(CoreError::Query(format!("Object not found: {name}")));
        };
        let header = object_info::map_header_row(header_row)?;

        let columns = self
            .meta_query(metadata::OBJECT_COLUMNS, &[&oid])
            .await?
            .iter()
            .map(object_info::map_column_row)
            .collect::<CoreResult<Vec<_>>>()?;

        let index_parts = self
            .meta_query(metadata::OBJECT_INDEXES, &[&oid])
            .await?
            .iter()
            .map(object_info::map_index_part)
            .collect::<CoreResult<Vec<_>>>()?;
        let indexes = object_info::group_index_parts(&index_parts);

        let fk_parts = self
            .meta_query(metadata::OBJECT_FOREIGN_KEYS, &[&oid])
            .await?
            .iter()
            .map(object_info::map_foreign_key_part)
            .collect::<CoreResult<Vec<_>>>()?;
        let (foreign_keys, referenced_by) = object_info::group_foreign_keys(&fk_parts);

        let triggers_result = match self.meta_query(metadata::OBJECT_TRIGGERS, &[&oid]).await {
            Ok(rows) => rows
                .iter()
                .map(object_info::map_trigger_row)
                .collect::<CoreResult<Vec<_>>>(),
            Err(err) => Err(err),
        };
        let triggers = match triggers_result {
            Ok(triggers) => triggers,
            Err(CoreError::Query(err)) => {
                tracing::debug!("failed to load triggers for {name}: {err}");
                Vec::new()
            }
            Err(err) => return Err(err),
        };

        Ok(ObjectDetails {
            schema: header.schema,
            name: header.name,
            kind: header.kind,
            columns,
            indexes,
            foreign_keys,
            referenced_by,
            row_estimate: header.row_estimate,
            triggers,
        })
    }

    async fn list_routines(&self, schema: Option<&str>) -> CoreResult<Vec<RoutineRef>> {
        let schema = schema.map(str::to_string);
        let params: [&(dyn ToSql + Sync); 1] = [&schema];
        let rows = self.meta_query(metadata::LIST_ROUTINES, &params).await?;
        rows.iter().map(object_info::map_routine_row).collect()
    }

    async fn list_sequences(&self, schema: Option<&str>) -> CoreResult<Vec<SequenceRef>> {
        let schema = schema.map(str::to_string);
        let params: [&(dyn ToSql + Sync); 1] = [&schema];
        let rows = self.meta_query(metadata::LIST_SEQUENCES, &params).await?;
        rows.iter().map(object_info::map_sequence_row).collect()
    }

    async fn get_routine_definition(&self, routine: &RoutineRef) -> CoreResult<String> {
        let schema = routine
            .schema
            .clone()
            .unwrap_or_else(|| "public".to_string());
        let arguments = routine.arguments.clone().unwrap_or_default();
        let params: [&(dyn ToSql + Sync); 3] = [&schema, &routine.name, &arguments];
        let rows = self
            .meta_query(metadata::ROUTINE_DEFINITION, &params)
            .await?;
        let display = match routine.schema.as_deref() {
            Some(schema) if !schema.is_empty() => format!("{schema}.{}", routine.name),
            _ => routine.name.clone(),
        };
        let Some(row) = rows.first() else {
            return Err(CoreError::Query(format!(
                "Routine not found: {display} (refresh the explorer)"
            )));
        };
        let definition: Option<String> = row.try_get("definition").map_err(map_pg_error)?;
        let Some(definition) = definition else {
            return Err(CoreError::Query(format!(
                "Routine definition is not available: {display}"
            )));
        };
        let mut sql = definition.trim_end().to_string();
        if !sql.ends_with(';') {
            sql.push(';');
        }
        Ok(sql)
    }

    async fn load_diagram(&self, scope: DiagramScope) -> CoreResult<DiagramSchema> {
        match scope {
            DiagramScope::Database => {
                self.load_diagram_tables(metadata::DIAGRAM_TABLES_DATABASE, &[])
                    .await
            }
            DiagramScope::Schema(schema) => {
                self.load_diagram_tables(metadata::DIAGRAM_TABLES_SCHEMA, &[&schema])
                    .await
            }
            DiagramScope::Table(table_id) => self.load_diagram_for_table(table_id).await,
            DiagramScope::Tables(mut ids) => {
                ids.sort();
                ids.dedup();
                if ids.is_empty() {
                    return Err(CoreError::Query(
                        "None of the selected tables were found".into(),
                    ));
                }
                let schemas: Vec<&str> = ids.iter().map(|id| id.schema.as_str()).collect();
                let names: Vec<&str> = ids.iter().map(|id| id.name.as_str()).collect();
                let params: [&(dyn ToSql + Sync); 2] = [&schemas, &names];
                let rows = self
                    .meta_query(metadata::DIAGRAM_TABLES_SELECTED, &params)
                    .await?;
                let table_rows = rows
                    .iter()
                    .map(diagram::map_table_row)
                    .collect::<CoreResult<Vec<_>>>()?;
                if table_rows.is_empty() {
                    return Err(CoreError::Query(
                        "None of the selected tables were found".into(),
                    ));
                }
                self.build_diagram(table_rows).await
            }
        }
    }

    fn open_session(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(self.new_session())
    }

    async fn execute(&self, request: QueryRequest) -> CoreResult<TabularResult> {
        self.ensure_open()?;
        // A token cancelled before the query started means the caller already gave up; running
        // the statement anyway would waste a round trip on work nobody will read.
        if request
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
        {
            return Err(CoreError::Cancelled);
        }
        // Layer 1: reject write SQL before opening a connection or touching the network.
        let read_only = sql_guard::enforce(&request, self.shared.read_only)?;
        let max_rows = request
            .max_rows
            .unwrap_or(DEFAULT_MAX_ROWS)
            .min(MAX_ROWS_LIMIT);

        let mut guard = self.exec.lock().await;
        // `disconnect()` may have run while we waited for the lock; re-check before a lazy
        // reconnect could leave a live connection on an already closed provider.
        self.ensure_open()?;
        let alive = guard
            .as_ref()
            .is_some_and(|connection| !connection.client.is_closed());
        if !alive {
            *guard = Some(PgConn::connect(&self.shared.config, &self.shared.tls).await?);
        }
        // Take the connection out of the slot so the query future can borrow the client mutably
        // (transactions need `&mut Client`) while cancellation still works through a copied token.
        let mut connection = guard
            .take()
            .ok_or_else(|| CoreError::Internal("missing exec connection".to_string()))?;
        let cancel_token = connection.cancel.clone();
        let tls = self.shared.tls.clone();

        let cancel_wait = async {
            match &request.cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let deadline = async {
            match request.timeout {
                Some(duration) => tokio::time::sleep(duration).await,
                None => std::future::pending::<()>().await,
            }
        };

        let mut work = Box::pin(run_statement(
            &mut connection.client,
            &request,
            read_only,
            max_rows,
        ));

        let (outcome, mut keep_connection) = tokio::select! {
            result = &mut work => (result, true),
            _ = cancel_wait => {
                tracing::debug!("cancelling PostgreSQL query");
                if let Err(err) = cancel_query(&cancel_token, &tls).await {
                    tracing::debug!("PostgreSQL cancel request failed: {err}");
                }
                let keep = drain_or_discard(&mut work).await;
                (Err(CoreError::Cancelled), keep)
            }
            _ = deadline => {
                tracing::debug!("PostgreSQL query exceeded its deadline");
                if let Err(err) = cancel_query(&cancel_token, &tls).await {
                    tracing::debug!("PostgreSQL cancel request failed: {err}");
                }
                let keep = drain_or_discard(&mut work).await;
                (Err(CoreError::Timeout), keep)
            }
        };

        drop(work);
        let mut outcome = outcome;
        if let Ok(statement_outcome) = &mut outcome
            && request.resolve_edit_target
            && !self.shared.read_only
        {
            if statement_outcome.in_transaction {
                // The editability lookup would run on the user's open transaction; a failed or
                // timed-out lookup could leave it aborted, and inline edits run on a separate
                // connection anyway, so they are not safe to apply to this result.
                statement_outcome.result.editability = Editability::Unavailable(
                    "Commit or roll back the open transaction to edit results".to_string(),
                );
            } else {
                let (editability, healthy) = match tokio::time::timeout(
                    EDIT_META_TIMEOUT,
                    resolve_editability(
                        &connection.client,
                        &request.sql,
                        statement_outcome.provenance.as_deref(),
                    ),
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => (
                        Editability::Unavailable("edit metadata lookup timed out".to_string()),
                        false,
                    ),
                };
                statement_outcome.result.editability = editability;
                if !healthy {
                    keep_connection = false;
                }
            }
        }
        if keep_connection && !connection.client.is_closed() {
            *guard = Some(connection);
        }

        outcome.map(|outcome| outcome.result)
    }

    async fn explain(&self, req: ExplainRequest) -> CoreResult<ExecutionPlan> {
        self.ensure_open()?;
        if req
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
        {
            return Err(CoreError::Cancelled);
        }
        let effective_read_only = req.effective_read_only(self.shared.read_only);
        // Reject non-explainable SQL before opening a connection or touching the network.
        ensure_explainable(&req.sql, req.mode, effective_read_only, Dialect::Postgres)?;

        let deadline = tokio::time::Instant::now() + req.timeout.unwrap_or(EXPLAIN_TIMEOUT);

        // The explain session is dedicated to this request: reusing the console connection would
        // roll back any transaction the user has open.
        let connect = PgConn::connect(&self.shared.config, &self.shared.tls);
        let cancel_wait = async {
            match &req.cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let mut connection = tokio::select! {
            result = connect => result?,
            _ = cancel_wait => return Err(CoreError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(CoreError::Timeout),
        };

        let cancel_token = connection.cancel.clone();
        let tls = self.shared.tls.clone();
        let explain_result = {
            let work = explain_with_connection(&mut connection.client, &req, effective_read_only);
            tokio::pin!(work);
            let cancel_wait = async {
                match &req.cancel {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                result = &mut work => result,
                _ = cancel_wait => {
                    tracing::debug!("cancelling PostgreSQL execution plan");
                    if let Err(err) = cancel_query(&cancel_token, &tls).await {
                        tracing::debug!("PostgreSQL cancel request failed: {err}");
                    }
                    Err(CoreError::Cancelled)
                }
                _ = tokio::time::sleep_until(deadline) => {
                    tracing::debug!("PostgreSQL execution plan exceeded its deadline");
                    if let Err(err) = cancel_query(&cancel_token, &tls).await {
                        tracing::debug!("PostgreSQL cancel request failed: {err}");
                    }
                    Err(CoreError::Timeout)
                }
            }
        };
        drop(connection);
        explain_result
    }

    async fn apply_edits(&self, batch: EditBatch) -> CoreResult<EditOutcome> {
        ensure_writable(self.shared.read_only || batch.read_only)?;
        validate_batch(&batch)?;
        self.ensure_open()?;

        let deadline = tokio::time::Instant::now() + EDIT_TIMEOUT;
        let mut connection = tokio::time::timeout_at(
            deadline,
            PgConn::connect(&self.shared.config, &self.shared.tls),
        )
        .await
        .map_err(|_| CoreError::Timeout)??;

        let tx = tokio::time::timeout_at(deadline, connection.client.transaction())
            .await
            .map_err(|_| CoreError::Timeout)?
            .map_err(map_pg_error)?;

        tokio::time::timeout_at(
            deadline,
            tx.batch_execute(
                "SET LOCAL lock_timeout = '5000ms'; SET LOCAL statement_timeout = '25000ms'",
            ),
        )
        .await
        .map_err(|_| CoreError::Timeout)?
        .map_err(map_pg_error)?;

        let mut outcome_rows = Vec::with_capacity(batch.rows.len());
        for (row_index, row) in batch.rows.iter().enumerate() {
            let statement = build_update(&batch.target, row)?;
            let (mut sql, params) = statement.parameterized();
            let mut returning = Vec::with_capacity(row.cells.len());
            for cell in &row.cells {
                let column = batch
                    .target
                    .columns
                    .get(cell.col)
                    .and_then(Option::as_ref)
                    .ok_or_else(|| {
                        CoreError::Internal("validated edit column is missing".to_string())
                    })?;
                returning.push(quote_ident(&column.name));
            }
            sql.push_str(" RETURNING ");
            sql.push_str(&returning.join(", "));

            let wrapped: Vec<Param<'_>> = params.iter().map(Param).collect();
            let refs: Vec<&(dyn ToSql + Sync)> = wrapped
                .iter()
                .map(|param| param as &(dyn ToSql + Sync))
                .collect();
            let rows = tokio::time::timeout_at(deadline, tx.query(sql.as_str(), &refs))
                .await
                .map_err(|_| CoreError::Timeout)?
                .map_err(map_pg_error)?;
            if rows.len() != 1 {
                let matched = rows.len() as u64;
                let _ = tx.rollback().await;
                return Err(CoreError::EditConflict {
                    row: row_index,
                    matched,
                });
            }
            outcome_rows.extend(rows_to_cells(rows));
        }

        match tokio::time::timeout_at(deadline, tx.commit()).await {
            Err(_) => Err(CoreError::CommitUnknown(
                "timed out while committing the edit transaction; outcome is unknown".to_string(),
            )),
            Ok(Ok(())) => Ok(EditOutcome { rows: outcome_rows }),
            Ok(Err(err)) => {
                if err.as_db_error().is_some() {
                    Err(map_pg_error(err))
                } else {
                    Err(CoreError::CommitUnknown(format!(
                        "connection lost during COMMIT: {err}"
                    )))
                }
            }
        }
    }
}

#[async_trait]
impl SqlAdminProvider for PostgresProvider {
    fn admin_object_kinds(&self) -> &'static [AdminObjectKind] {
        &[AdminObjectKind::Roles, AdminObjectKind::Tablespaces]
    }

    async fn list_admin_objects(&self, kind: AdminObjectKind) -> CoreResult<AdminObjectList> {
        match kind {
            AdminObjectKind::Roles => {
                let filter: Option<String> = None;
                let params: [&(dyn ToSql + Sync); 1] = [&filter];
                let rows = self.meta_query(metadata::LIST_ROLES, &params).await?;
                let objects = rows
                    .iter()
                    .map(|row| {
                        let (role, _) = sql_admin::map_role_row(row)?;
                        Ok(AdminObject::Role(role))
                    })
                    .collect::<CoreResult<Vec<_>>>()?;
                Ok(AdminObjectList {
                    objects,
                    partial: false,
                })
            }
            AdminObjectKind::Tablespaces => {
                let rows = self.meta_query(metadata::LIST_TABLESPACES, &[]).await?;
                let objects = rows
                    .iter()
                    .map(|row| Ok(AdminObject::Tablespace(sql_admin::map_tablespace_row(row)?)))
                    .collect::<CoreResult<Vec<_>>>()?;
                Ok(AdminObjectList {
                    objects,
                    partial: false,
                })
            }
            _ => Err(CoreError::Unsupported(
                "admin object kind is not supported by PostgreSQL",
            )),
        }
    }

    async fn role_details(&self, role: &str) -> CoreResult<RoleDetails> {
        let role_name = role.to_string();
        let params: [&(dyn ToSql + Sync); 1] = [&role_name];
        let rows = self.meta_query(metadata::LIST_ROLES, &params).await?;
        let Some(row) = rows.first() else {
            return Err(CoreError::Query(format!("Role not found: {role}")));
        };
        let (role_info, is_current_user) = sql_admin::map_role_row(row)?;

        let version_rows = self.meta_query(metadata::SERVER_VERSION_NUM, &[]).await?;
        let server_version = version_rows
            .first()
            .and_then(|row| row.try_get::<_, i32>("server_version").ok())
            .and_then(|version| u32::try_from(version).ok())
            .ok_or_else(|| CoreError::Query("could not read server_version_num".to_string()))?;

        let membership_rows = self.meta_query(metadata::ROLE_MEMBERSHIPS, &params).await?;
        let member_of = membership_rows
            .iter()
            .map(sql_admin::map_membership_row)
            .collect::<CoreResult<Vec<_>>>()?;

        let grant_rows = self.meta_query(metadata::ROLE_GRANTS, &params).await?;
        let grants = sql_admin::collect_grants(grant_rows.iter())?;

        Ok(RoleDetails {
            role: role_info,
            member_of,
            grants,
            server_version,
            is_current_user,
        })
    }

    async fn apply_role_change(&self, change: RoleChange) -> CoreResult<()> {
        ensure_writable(self.shared.read_only)?;
        validate_role_change(&change).map_err(validation_error)?;
        self.ensure_open()?;

        let deadline = tokio::time::Instant::now() + EDIT_TIMEOUT;
        let mut connection = tokio::time::timeout_at(
            deadline,
            PgConn::connect(&self.shared.config, &self.shared.tls),
        )
        .await
        .map_err(|_| CoreError::Timeout)??;

        let tx = tokio::time::timeout_at(deadline, connection.client.transaction())
            .await
            .map_err(|_| CoreError::Timeout)?
            .map_err(map_pg_error)?;

        tokio::time::timeout_at(
            deadline,
            tx.batch_execute(
                "SET LOCAL lock_timeout = '5000ms'; SET LOCAL statement_timeout = '25000ms'",
            ),
        )
        .await
        .map_err(|_| CoreError::Timeout)?
        .map_err(map_pg_error)?;

        let encoded_password = if let Some(password) = &change.password {
            if password.is_empty() {
                None
            } else {
                let rows =
                    tokio::time::timeout_at(deadline, tx.query("SHOW password_encryption", &[]))
                        .await
                        .map_err(|_| CoreError::Timeout)?
                        .map_err(map_pg_error)?;
                let mode: String = rows
                    .first()
                    .and_then(|row| row.try_get::<_, String>(0).ok())
                    .unwrap_or_default();
                let encoded = if mode.eq_ignore_ascii_case("md5") || mode.eq_ignore_ascii_case("on")
                {
                    postgres_protocol::password::md5(
                        password.expose().as_bytes(),
                        &change.desired.name,
                    )
                } else {
                    postgres_protocol::password::scram_sha_256(password.expose().as_bytes())
                };
                Some(encoded)
            }
        } else {
            None
        };

        let password_sql = match &encoded_password {
            Some(encoded) => PasswordSql::Encoded(encoded.as_str()),
            None => PasswordSql::Redacted,
        };
        let statements = role_change_sql(&change, password_sql)?;
        for statement in &statements {
            let outcome = tokio::time::timeout_at(deadline, tx.batch_execute(statement)).await;
            let failure = match outcome {
                Err(_) => Some(CoreError::Timeout),
                Ok(Err(err)) => Some(sql_admin::redact_error(
                    map_pg_error(err),
                    encoded_password.as_deref(),
                )),
                Ok(Ok(())) => None,
            };
            if let Some(failure) = failure {
                let _ = tokio::time::timeout(Duration::from_secs(3), tx.rollback()).await;
                return Err(failure);
            }
        }

        let name = change.desired.name.clone();
        let verify = async {
            let params: [&(dyn ToSql + Sync); 1] = [&name];
            let role_rows = tx
                .query(metadata::LIST_ROLES, &params)
                .await
                .map_err(map_pg_error)?;
            let Some(row) = role_rows.first() else {
                return Ok::<Vec<String>, CoreError>(vec![
                    "role not found after apply".to_string(),
                ]);
            };
            let (final_role, _) = sql_admin::map_role_row(row)?;
            let grant_rows = tx
                .query(metadata::ROLE_GRANTS, &params)
                .await
                .map_err(map_pg_error)?;
            let final_grants = sql_admin::collect_grants(grant_rows.iter())?;
            Ok::<Vec<String>, CoreError>(sql_admin::verification_failures(
                &change,
                &final_role,
                &final_grants,
            ))
        };
        let failures = match tokio::time::timeout_at(deadline, verify).await {
            Ok(Ok(failures)) => failures,
            Ok(Err(err)) => {
                let _ = tokio::time::timeout(Duration::from_secs(3), tx.rollback()).await;
                return Err(sql_admin::redact_error(err, encoded_password.as_deref()));
            }
            Err(_) => {
                let _ = tokio::time::timeout(Duration::from_secs(3), tx.rollback()).await;
                return Err(CoreError::Timeout);
            }
        };
        if !failures.is_empty() {
            let _ = tokio::time::timeout(Duration::from_secs(3), tx.rollback()).await;
            return Err(CoreError::Query(format!(
                "server did not apply: {}",
                failures.join("; ")
            )));
        }

        match tokio::time::timeout_at(deadline, tx.commit()).await {
            Err(_) => Err(CoreError::CommitUnknown(
                "timed out while committing the role change transaction; outcome is unknown"
                    .to_string(),
            )),
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                if err.as_db_error().is_some() {
                    Err(sql_admin::redact_error(
                        map_pg_error(err),
                        encoded_password.as_deref(),
                    ))
                } else {
                    let message = format!("connection lost during COMMIT: {err}");
                    Err(CoreError::CommitUnknown(sql_admin::redact_text(
                        &message,
                        encoded_password.as_deref(),
                    )))
                }
            }
        }
    }
}

fn validation_error(errors: Vec<RoleFieldError>) -> CoreError {
    let message = errors
        .iter()
        .map(|error| format!("{}: {}", error.field, error.message))
        .collect::<Vec<_>>()
        .join("; ");
    CoreError::Query(format!("invalid role change: {message}"))
}

/// Parses and re-quotes a possibly qualified object name for PostgreSQL.
fn quote_object_name(name: &str) -> CoreResult<String> {
    if name.trim().is_empty() {
        return Err(CoreError::Query(
            "Object name must not be empty".to_string(),
        ));
    }
    let parts = parse_object_name(name, Dialect::Postgres)
        .ok_or_else(|| CoreError::Query(format!("Invalid object name: {name}")))?;
    Ok(parts
        .iter()
        .map(|part| quote_ident(part))
        .collect::<Vec<_>>()
        .join("."))
}

/// Builds the `EXPLAIN` statement sent to PostgreSQL for `sql`.
fn build_explain_sql(sql: &str, mode: ExplainMode) -> String {
    match mode {
        ExplainMode::Estimated => format!("EXPLAIN (FORMAT JSON, VERBOSE)\n{sql}"),
        ExplainMode::Actual => format!("EXPLAIN (ANALYZE, BUFFERS, VERBOSE, FORMAT JSON)\n{sql}"),
    }
}

/// Runs `EXPLAIN` inside a dedicated connection's transaction and always rolls it back.
async fn explain_with_connection(
    client: &mut Client,
    request: &ExplainRequest,
    effective_read_only: bool,
) -> CoreResult<ExecutionPlan> {
    let transaction_read_only = request.mode == ExplainMode::Estimated || effective_read_only;
    let tx = client
        .build_transaction()
        .read_only(transaction_read_only)
        .start()
        .await
        .map_err(map_pg_error)?;

    let outcome = explain_in_transaction(&tx, request).await;
    // Even a writable actual plan must never commit the explained statement's effects.
    if let Err(err) = tx.rollback().await {
        tracing::debug!("failed to roll back the EXPLAIN transaction: {err}");
    }
    outcome
}

async fn explain_in_transaction(
    tx: &tokio_postgres::Transaction<'_>,
    request: &ExplainRequest,
) -> CoreResult<ExecutionPlan> {
    if let Some(timeout) = request.timeout {
        let milliseconds = statement_timeout_millis(timeout);
        tx.batch_execute(&format!("SET LOCAL statement_timeout = '{milliseconds}ms'"))
            .await
            .map_err(map_pg_error)?;
    }

    let explain_sql = build_explain_sql(&request.sql, request.mode);
    // The extended protocol rejects multi-statement strings such as `SELECT 1; DROP TABLE x`
    // during parse, so there is deliberately no simple-query fallback here.
    let statement = tx.prepare(&explain_sql).await.map_err(map_pg_error)?;
    let expected_params = statement.params().len();
    if expected_params != 0 {
        return Err(CoreError::Query(
            "EXPLAIN does not support unbound $n parameters".to_string(),
        ));
    }

    let rows = tx.query(&statement, &[]).await.map_err(map_pg_error)?;
    let mut raw_json = String::new();
    for row in rows {
        let raw = row.try_get::<_, RawValue<'_>>(0).map_err(map_pg_error)?;
        let Some(bytes) = raw.bytes else {
            continue;
        };
        match decode(row.columns()[0].type_(), bytes) {
            CellValue::Text(value) | CellValue::Other(value) => raw_json.push_str(&value),
            CellValue::Null => {}
            other => raw_json.push_str(&other.to_string()),
        }
    }
    if raw_json.is_empty() {
        return Err(CoreError::Query(
            "No execution plan was returned for this statement".to_string(),
        ));
    }

    match parse_postgres_plan(&raw_json) {
        Ok(mut plan) => {
            plan.mode = request.mode;
            Ok(plan)
        }
        Err(parse_err) => Ok(raw_only_plan(
            raw_json,
            PlanFormat::Json,
            Dialect::Postgres,
            request.mode,
            parse_err.to_string(),
        )),
    }
}

async fn cancel_query(token: &CancelToken, tls: &TlsSetup) -> CoreResult<()> {
    let token = token.clone();
    let tls = tls.clone();
    let request = async move {
        match tls {
            TlsSetup::None => token.cancel_query(NoTls).await,
            TlsSetup::Rustls(make) => token.cancel_query(make).await,
        }
    };

    tokio::time::timeout(CANCEL_DRAIN_TIMEOUT, request)
        .await
        .map_err(|_| CoreError::Timeout)?
        .map_err(map_pg_error)?;
    Ok(())
}

/// Waits for a cancelled query to finish, returning whether the connection can be reused.
async fn drain_or_discard<F, T>(work: &mut F) -> bool
where
    F: Future<Output = CoreResult<T>> + Unpin,
{
    match tokio::time::timeout(CANCEL_DRAIN_TIMEOUT, work).await {
        Ok(result) => {
            tracing::debug!(
                "cancelled PostgreSQL query drained: {:?}",
                result.map(|_| ())
            );
            true
        }
        Err(_) => {
            tracing::warn!(
                "cancelled PostgreSQL query did not drain within the grace period; dropping the \
                 connection so the next query reconnects"
            );
            false
        }
    }
}

async fn run_statement(
    client: &mut Client,
    request: &QueryRequest,
    read_only: bool,
    max_rows: usize,
) -> CoreResult<StatementOutcome> {
    match client.prepare(&request.sql).await {
        Ok(statement) => execute_prepared(client, &statement, request, read_only, max_rows).await,
        Err(err)
            if is_multi_statement_error(&err)
                || (request.params.is_empty() && is_extended_protocol_unsupported(&err)) =>
        {
            let result = execute_multi(client, request, read_only, max_rows).await?;
            Ok(StatementOutcome {
                result,
                provenance: None,
                in_transaction: false,
            })
        }
        Err(err) => Err(map_pg_error(err)),
    }
}

async fn execute_prepared(
    client: &mut Client,
    statement: &Statement,
    request: &QueryRequest,
    read_only: bool,
    max_rows: usize,
) -> CoreResult<StatementOutcome> {
    let expected_params = statement.params().len();
    if expected_params != request.params.len() {
        return Err(CoreError::Query(format!(
            "query expects {expected_params} parameters, but {} were supplied",
            request.params.len()
        )));
    }

    let provenance: Vec<ColumnProvenance> = statement
        .columns()
        .iter()
        .map(|column| ColumnProvenance {
            table_oid: column.table_oid(),
            column_id: column.column_id(),
        })
        .collect();
    let params: Vec<Param<'_>> = request.params.iter().map(Param).collect();
    let portal_rows = max_rows.saturating_add(1).min(i32::MAX as usize) as i32;
    let columns = statement_columns(statement);
    let portal_eligible = can_use_portal_limit(&request.sql, max_rows);
    let in_user_transaction = if !read_only
        && (portal_eligible || (request.resolve_edit_target && !columns.is_empty()))
    {
        connection_in_transaction(client).await?
    } else {
        false
    };

    if read_only || portal_eligible {
        if read_only || !in_user_transaction {
            // Layer 2: a read-only session refuses writes inside this transaction even if the
            // string guard was bypassed. On a writable connection the transaction still gives us
            // a portal whose server-side `Execute(max_rows)` stops execution after `max_rows + 1`
            // rows, then commits normally so side effects of a read query behave as before. The
            // transaction is left in the server's default read/write mode so
            // `SET default_transaction_read_only = on` is respected.
            let mut builder = client.build_transaction();
            if read_only {
                builder = builder.read_only(true);
            }
            let transaction = builder.start().await.map_err(map_pg_error)?;
            if read_only && let Some(timeout) = request.timeout {
                let milliseconds = statement_timeout_millis(timeout);
                if let Err(err) = transaction
                    .batch_execute(&format!("SET LOCAL statement_timeout = {milliseconds}"))
                    .await
                {
                    let _ = transaction.rollback().await;
                    return Err(map_pg_error(err));
                }
            }

            let portal = match transaction.bind_raw(statement, params.iter()).await {
                Ok(portal) => portal,
                Err(err) => {
                    let _ = transaction.rollback().await;
                    return Err(map_pg_error(err));
                }
            };

            // `query_portal` is the collected form of `query_portal_raw`; the portal row limit
            // keeps the server from streaming more than `max_rows + 1` rows.
            let rows = match transaction.query_portal(&portal, portal_rows).await {
                Ok(rows) => rows,
                Err(err) => {
                    let _ = transaction.rollback().await;
                    return Err(map_pg_error(err));
                }
            };

            if read_only {
                transaction.rollback().await.map_err(map_pg_error)?;
            } else {
                transaction.commit().await.map_err(map_pg_error)?;
            }
            return Ok(StatementOutcome {
                result: rows_to_result(&columns, rows, max_rows),
                provenance: Some(provenance),
                in_transaction: false,
            });
        }

        if can_use_cursor_in_transaction(&request.sql) {
            return execute_cursor_in_transaction(
                client,
                request,
                &params,
                portal_rows,
                &columns,
                &provenance,
                max_rows,
            )
            .await;
        }
        // Statements PostgreSQL cannot DECLARE a cursor for (`SHOW`, `EXPLAIN`) fall through to
        // the direct streaming path without ever issuing transaction control statements.
    }

    if statement.columns().is_empty() {
        let affected = client
            .execute_raw(statement, params.iter())
            .await
            .map_err(map_pg_error)?;
        return Ok(StatementOutcome {
            result: TabularResult {
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: Some(affected),
                truncated: false,
                editability: Editability::Unknown,
            },
            provenance: Some(provenance),
            in_transaction: in_user_transaction,
        });
    }

    // Writable DML with a result set (for example `UPDATE ... RETURNING`) runs straight on the
    // connection. Wrapping a user statement in an implicit `BEGIN`/`COMMIT` would change its
    // meaning: an explicit transaction block inside the script would nest, and a `COMMIT`
    // failure would surface after the writes already landed. Instead the row limit is enforced
    // client side by streaming `max_rows + 1` rows and letting the portal drop early;
    // `tokio-postgres` keeps draining the remaining backend messages so the connection stays
    // usable.
    let stream = client
        .query_raw(statement, params.iter())
        .await
        .map_err(map_pg_error)?;
    let mut stream = pin!(stream);
    let mut rows = Vec::new();
    while let Some(row) = stream.next().await {
        rows.push(row.map_err(map_pg_error)?);
        if rows.len() > max_rows {
            break;
        }
    }

    let truncated = rows.len() > max_rows;
    rows.truncate(max_rows);

    Ok(StatementOutcome {
        result: TabularResult {
            columns,
            rows: rows_to_cells(rows),
            rows_affected: None,
            truncated,
            editability: Editability::Unknown,
        },
        provenance: Some(provenance),
        in_transaction: in_user_transaction,
    })
}

async fn execute_multi(
    client: &mut Client,
    request: &QueryRequest,
    read_only: bool,
    max_rows: usize,
) -> CoreResult<TabularResult> {
    if !request.params.is_empty() {
        return Err(CoreError::Unsupported(
            "parameters are not supported in multi-statement scripts",
        ));
    }

    if !read_only {
        let messages = client
            .simple_query(&request.sql)
            .await
            .map_err(map_pg_error)?;
        return Ok(simple_messages_to_result(messages, max_rows));
    }

    client
        .batch_execute("BEGIN TRANSACTION READ ONLY")
        .await
        .map_err(map_pg_error)?;

    let result = client.simple_query(&request.sql).await;
    let rollback = client.batch_execute("ROLLBACK").await;

    let messages = result.map_err(map_pg_error)?;
    rollback.map_err(map_pg_error)?;
    Ok(simple_messages_to_result(messages, max_rows))
}

static CURSOR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_cursor_name() -> String {
    let counter = CURSOR_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("kestrel_cursor_{counter}")
}

/// Probes whether the connection is already inside a user-started transaction.
///
/// `now()` is fixed at transaction start while `statement_timestamp()` tracks the current
/// statement, so they differ only inside an explicit transaction block (including
/// `COMMIT AND CHAIN`). In autocommit mode each statement runs in its own implicit transaction and
/// both timestamps describe the same statement.
async fn connection_in_transaction(client: &mut Client) -> CoreResult<bool> {
    let messages = client
        .simple_query("SELECT pg_catalog.now() <> pg_catalog.statement_timestamp()")
        .await
        .map_err(map_pg_error)?;
    for message in messages {
        if let SimpleQueryMessage::Row(row) = message {
            let value = row.try_get(0).map_err(map_pg_error)?;
            return Ok(matches!(value, Some("t") | Some("true")));
        }
    }
    Err(CoreError::Internal(
        "transaction state probe returned no rows".to_string(),
    ))
}

/// Runs a portal-eligible read inside an already-open user transaction through a cursor.
///
/// Never issues `START TRANSACTION`, `COMMIT`, or `ROLLBACK`, so the user's transaction state and
/// `READ ONLY` mode are preserved.
async fn execute_cursor_in_transaction(
    client: &mut Client,
    request: &QueryRequest,
    params: &[Param<'_>],
    portal_rows: i32,
    columns: &[ColumnMeta],
    provenance: &[ColumnProvenance],
    max_rows: usize,
) -> CoreResult<StatementOutcome> {
    let cursor = next_cursor_name();
    let declare_sql = format!("DECLARE \"{cursor}\" NO SCROLL CURSOR FOR\n{}", request.sql);
    let declare = client.prepare(&declare_sql).await.map_err(map_pg_error)?;
    client
        .execute_raw(&declare, params.iter())
        .await
        .map_err(map_pg_error)?;

    let fetch_sql = format!("FETCH FORWARD {portal_rows} FROM \"{cursor}\"");
    let fetch_result = client.query(fetch_sql.as_str(), &[]).await;
    let close_result = client.batch_execute(&format!("CLOSE \"{cursor}\"")).await;

    let rows = match fetch_result {
        Ok(rows) => {
            close_result.map_err(map_pg_error)?;
            rows
        }
        Err(err) => {
            // A failed FETCH aborts the user's transaction, so CLOSE will fail as well; leave the
            // transaction aborted for the user to roll back explicitly.
            if let Err(close_err) = close_result {
                tracing::debug!("failed to close cursor {cursor}: {close_err}");
            }
            return Err(map_pg_error(err));
        }
    };

    Ok(StatementOutcome {
        result: rows_to_result(columns, rows, max_rows),
        provenance: Some(provenance.to_vec()),
        in_transaction: true,
    })
}

/// Whether a query can run through a row-limited portal.
///
/// The portal limit only applies to one plain read-only statement. Multiple statements must use
/// the simple-query path, and writes with `RETURNING` keep their existing direct execution path
/// so an implicit transaction cannot change their semantics.
fn can_use_portal_limit(sql: &str, max_rows: usize) -> bool {
    if max_rows == 0 || !is_single_statement(sql) {
        return false;
    }

    let Some(keyword) = first_keyword(sql) else {
        return false;
    };
    if !matches!(
        keyword.as_str(),
        "SELECT" | "WITH" | "TABLE" | "VALUES" | "SHOW" | "EXPLAIN" | "DESCRIBE" | "DESC"
    ) {
        return false;
    }

    sql_guard::ensure_read_only(sql).is_ok()
}

/// Whether PostgreSQL accepts `DECLARE ... CURSOR FOR <sql>` for this statement.
///
/// `SHOW` and `EXPLAIN` return result sets but are rejected by `DECLARE CURSOR`, so those fall
/// back to direct streaming inside an open user transaction.
fn can_use_cursor_in_transaction(sql: &str) -> bool {
    let Some(keyword) = first_keyword(sql) else {
        return false;
    };
    matches!(keyword.as_str(), "SELECT" | "WITH" | "TABLE" | "VALUES")
}

/// Whether `sql` contains exactly one non-empty statement.
///
/// Semicolons inside string literals, quoted identifiers, dollar-quoted bodies and comments do
/// not split statements.
fn is_single_statement(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut index = 0usize;
    let mut statements = 0usize;
    let mut has_token = false;

    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_whitespace() {
            index += 1;
        } else if byte == b';' {
            if has_token {
                statements += 1;
                has_token = false;
            }
            index += 1;
        } else if byte == b'-' && bytes.get(index + 1) == Some(&b'-') {
            index += 2;
            while index < bytes.len() && !matches!(bytes[index], b'\n' | b'\r') {
                index += 1;
            }
        } else if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index = skip_block_comment(bytes, index);
        } else if byte == b'\'' {
            index = skip_single_quoted(bytes, index);
            has_token = true;
        } else if byte == b'"' {
            index = skip_double_quoted(bytes, index);
            has_token = true;
        } else if byte == b'$'
            && let Some(next) = skip_dollar_quoted(bytes, index)
        {
            index = next;
            has_token = true;
        } else {
            index += 1;
            has_token = true;
        }
    }

    if has_token {
        statements += 1;
    }
    statements == 1
}

/// The first keyword of `sql`, ignoring leading whitespace and comments.
fn first_keyword(sql: &str) -> Option<String> {
    let bytes = sql.as_bytes();
    let start = skip_sql_trivia(bytes, 0);
    let mut end = start;
    while end < bytes.len() && (bytes[end].is_ascii_alphabetic() || bytes[end] == b'_') {
        end += 1;
    }
    if end == start {
        return None;
    }
    Some(sql[start..end].to_ascii_uppercase())
}

fn skip_sql_trivia(bytes: &[u8], mut index: usize) -> usize {
    loop {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if bytes.get(index) == Some(&b'-') && bytes.get(index + 1) == Some(&b'-') {
            index += 2;
            while index < bytes.len() && !matches!(bytes[index], b'\n' | b'\r') {
                index += 1;
            }
            continue;
        }
        if bytes.get(index) == Some(&b'/') && bytes.get(index + 1) == Some(&b'*') {
            index = skip_block_comment(bytes, index);
            continue;
        }
        return index;
    }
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

fn skip_single_quoted(bytes: &[u8], start: usize) -> usize {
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

fn skip_double_quoted(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == b'"' {
            if bytes.get(index + 1) == Some(&b'"') {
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

fn skip_dollar_quoted(bytes: &[u8], start: usize) -> Option<usize> {
    let mut tag_end = start + 1;
    if let Some(&first) = bytes.get(tag_end)
        && (first.is_ascii_alphabetic() || first == b'_')
    {
        tag_end += 1;
        while tag_end < bytes.len()
            && (bytes[tag_end].is_ascii_alphanumeric() || bytes[tag_end] == b'_')
        {
            tag_end += 1;
        }
    }
    if bytes.get(tag_end) != Some(&b'$') {
        return None;
    }

    let tag = &bytes[start..=tag_end];
    let mut index = tag_end + 1;
    while index + tag.len() <= bytes.len() {
        if &bytes[index..index + tag.len()] == tag {
            return Some(index + tag.len());
        }
        index += 1;
    }
    Some(bytes.len())
}

fn is_extended_protocol_unsupported(err: &tokio_postgres::Error) -> bool {
    err.as_db_error()
        .is_some_and(|db_error| db_error.code().code() == "0A000")
}

fn statement_columns(statement: &Statement) -> Vec<ColumnMeta> {
    statement
        .columns()
        .iter()
        .map(|column| ColumnMeta {
            name: column.name().to_string(),
            type_name: Some(column.type_().name().to_string()),
            nullable: None,
        })
        .collect()
}

fn rows_to_result(columns: &[ColumnMeta], mut rows: Vec<Row>, max_rows: usize) -> TabularResult {
    let truncated = rows.len() > max_rows;
    rows.truncate(max_rows);

    TabularResult {
        columns: columns.to_vec(),
        rows: rows_to_cells(rows),
        rows_affected: None,
        truncated,
        editability: Editability::Unknown,
    }
}

fn rows_to_cells(rows: Vec<Row>) -> Vec<Vec<CellValue>> {
    rows.into_iter()
        .map(|row| {
            let mut cells = Vec::with_capacity(row.len());
            for index in 0..row.len() {
                let raw = row.try_get::<_, RawValue<'_>>(index);
                let cell = match raw {
                    Ok(raw) => match raw.bytes {
                        Some(bytes) => decode(row.columns()[index].type_(), bytes),
                        None => CellValue::Null,
                    },
                    Err(err) => CellValue::Other(Arc::from(format!("<decode error: {err}>"))),
                };
                cells.push(cell);
            }
            cells
        })
        .collect()
}

fn simple_messages_to_result(messages: Vec<SimpleQueryMessage>, max_rows: usize) -> TabularResult {
    let mut columns = Vec::new();
    let mut rows: Vec<Vec<CellValue>> = Vec::new();
    let mut rows_affected = None;
    let mut truncated = false;

    for message in messages {
        match message {
            SimpleQueryMessage::RowDescription(description) => {
                columns = description
                    .iter()
                    .map(|column| ColumnMeta::new(column.name()))
                    .collect();
                rows.clear();
                rows_affected = None;
                truncated = false;
            }
            SimpleQueryMessage::Row(row) => {
                if rows.len() >= max_rows {
                    truncated = true;
                    continue;
                }

                let mut cells = Vec::with_capacity(row.len());
                let mut failed = false;
                for index in 0..row.len() {
                    match row.try_get(index) {
                        Ok(Some(value)) => cells.push(CellValue::Text(Arc::from(value))),
                        Ok(None) => cells.push(CellValue::Null),
                        Err(err) => {
                            tracing::debug!("simple query row decode failed: {err}");
                            failed = true;
                            break;
                        }
                    }
                }
                if !failed {
                    rows.push(cells);
                }
            }
            SimpleQueryMessage::CommandComplete(count) if columns.is_empty() => {
                rows_affected = Some(count);
            }
            _ => {}
        }
    }

    TabularResult {
        columns,
        rows,
        rows_affected,
        truncated,
        editability: Editability::Unknown,
    }
}

fn statement_timeout_millis(timeout: Duration) -> u64 {
    let millis = timeout.as_millis().max(1);
    u64::try_from(millis)
        .unwrap_or(u64::MAX)
        .min(i32::MAX as u64)
}

fn is_multi_statement_error(err: &tokio_postgres::Error) -> bool {
    err.as_db_error().is_some_and(|db_error| {
        db_error.code().code() == "42601" && db_error.message().contains("multiple commands")
    })
}

/// Maps a SQLSTATE to a Kestrel error without server context.
///
/// Used for classification and by tests; [`map_pg_error`] adds the server message.
pub fn map_sqlstate(code: &str) -> CoreError {
    match code {
        "28P01" | "28000" => CoreError::Auth(format!("authentication failed (SQLSTATE {code})")),
        "57014" => CoreError::Cancelled,
        "25006" => CoreError::ReadOnlyViolation(
            "server rejected the statement because the transaction is read-only".into(),
        ),
        other => CoreError::Query(format!("database error (SQLSTATE {other})")),
    }
}

/// Maps a `tokio-postgres` error to a [`CoreError`].
pub fn map_pg_error(err: tokio_postgres::Error) -> CoreError {
    let Some(db_error) = err.as_db_error() else {
        return CoreError::Connection(err.to_string());
    };

    match db_error.code().code() {
        "28P01" | "28000" => {
            CoreError::Auth(format!("authentication failed: {}", db_error.message()))
        }
        "57014" => CoreError::Cancelled,
        "25006" => CoreError::ReadOnlyViolation(
            "server rejected the statement because the transaction is read-only".into(),
        ),
        code => CoreError::Query(format!("{} (SQLSTATE {code})", db_error.message())),
    }
}

/// A query parameter encoded in PostgreSQL's text format.
///
/// Text format keeps parameter handling independent of the type inferred by the server: integers,
/// floats, booleans and bytea all use their textual input representation, which PostgreSQL parses
/// exactly like a literal. That avoids `ToSql` type mismatches such as an `i64` sent to an `int4`
/// parameter.
struct Param<'a>(&'a CellValue);

impl std::fmt::Debug for Param<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print parameter values: they may contain secrets.
        let kind = match self.0 {
            CellValue::Null => "null",
            CellValue::Bool(_) => "bool",
            CellValue::Int(_) => "int",
            CellValue::Float(_) => "float",
            CellValue::Text(_) => "text",
            CellValue::Bytes(_) => "bytes",
            CellValue::Other(_) => "other",
        };
        formatter.write_str(kind)
    }
}

impl ToSql for Param<'_> {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        match self.0 {
            CellValue::Null => Ok(IsNull::Yes),
            CellValue::Bytes(bytes) => {
                out.extend_from_slice(kestrel_core::hex_bytes(bytes).as_bytes());
                Ok(IsNull::No)
            }
            CellValue::Float(value) => {
                let text = match *value {
                    value if value.is_nan() => "NaN".to_string(),
                    value if value == f64::INFINITY => "Infinity".to_string(),
                    value if value == f64::NEG_INFINITY => "-Infinity".to_string(),
                    value => value.to_string(),
                };
                out.extend_from_slice(text.as_bytes());
                Ok(IsNull::No)
            }
            value => {
                out.extend_from_slice(value.to_string().as_bytes());
                Ok(IsNull::No)
            }
        }
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn encode_format(&self, _ty: &Type) -> Format {
        Format::Text
    }

    postgres_types::to_sql_checked!();
}

/// Creates [`PostgresProvider`] instances for PostgreSQL profiles.
pub struct PostgresProviderFactory;

#[async_trait]
impl ProviderFactory for PostgresProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Postgres
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::Postgres
            && matches!(&profile.auth, AuthMethod::Credentials { .. })
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let password = match profile.auth.secret_key() {
            Some(key) => secrets.get(key)?,
            None => None,
        };
        let has_explicit_database = profile
            .database
            .as_deref()
            .map(str::trim)
            .is_some_and(|database| !database.is_empty());
        let config = build_config(profile, password)?;
        let tls = TlsSetup::for_mode(profile.tls)?;

        match PostgresProvider::open(config.clone(), profile.id, profile.read_only, tls.clone())
            .await
        {
            Ok(provider) => Ok(Arc::new(provider)),
            Err(err) if !has_explicit_database && is_default_db_permission_error(&err) => {
                // Mirror libpq/psql: when the default "postgres" maintenance database is
                // restricted (e.g. REVOKE CONNECT FROM PUBLIC), try a database matching the
                // username before failing with an actionable hint.
                if let Some(username) = config
                    .get_user()
                    .map(str::trim)
                    .filter(|user| !user.is_empty() && *user != DEFAULT_DATABASE)
                    .map(str::to_string)
                {
                    let mut fallback = config;
                    fallback.dbname(&username);
                    if let Ok(provider) =
                        PostgresProvider::open(fallback, profile.id, profile.read_only, tls).await
                    {
                        return Ok(Arc::new(provider));
                    }
                }
                Err(default_db_permission_hint(err))
            }
            Err(err) => Err(err),
        }
    }
}

fn is_default_db_permission_error(err: &CoreError) -> bool {
    match err {
        CoreError::Query(message) | CoreError::Auth(message) => message.contains("SQLSTATE 42501"),
        _ => false,
    }
}

fn default_db_permission_hint(err: CoreError) -> CoreError {
    CoreError::Auth(format!(
        "{err}. Specify a database name your account has access to in the Database field."
    ))
}

#[derive(Debug, Clone)]
struct PgColumnCatalog {
    attnum: i16,
    name: String,
    sql_type: String,
    nullable: bool,
    typtype: String,
    typname: String,
    is_primary_key: bool,
    class: ValueClass,
    editable: Result<(), String>,
    comparable: bool,
}

fn classify_pg_type(typtype: &str, typname: &str, is_array: bool) -> ValueClass {
    if is_array {
        return ValueClass::Other;
    }
    if typtype == "e" {
        return ValueClass::Text;
    }
    match typname {
        "int2" | "int4" | "int8" | "oid" => ValueClass::Integer,
        "numeric" => ValueClass::Decimal,
        "float4" | "float8" => ValueClass::Float,
        "bool" => ValueClass::Bool,
        "uuid" => ValueClass::Uuid,
        "date" | "time" | "timetz" | "timestamp" | "timestamptz" => ValueClass::Temporal,
        "text" | "varchar" | "bpchar" | "char" | "name" | "citext" => ValueClass::Text,
        "json" | "jsonb" => ValueClass::Json,
        _ => ValueClass::Other,
    }
}

/// Types whose PostgreSQL binary representation `decode` renders faithfully and which can be
/// round-tripped through the text parameter encoder without lossy conversions.
fn pg_type_editable(typtype: &str, typname: &str) -> bool {
    if typtype == "e" {
        return true;
    }
    if typtype != "b" {
        return false;
    }
    matches!(
        typname,
        "bool"
            | "int2"
            | "int4"
            | "int8"
            | "oid"
            | "float4"
            | "float8"
            | "numeric"
            | "text"
            | "varchar"
            | "bpchar"
            | "name"
            | "xml"
            | "citext"
            | "json"
            | "jsonb"
            | "uuid"
            | "date"
            | "time"
            | "timestamp"
            | "timestamptz"
            | "interval"
            | "inet"
            | "cidr"
    )
}

fn pg_pk_type_allowed(column: &PgColumnCatalog) -> bool {
    pg_type_editable(&column.typtype, &column.typname)
        && (column.typtype == "e"
            || matches!(
                column.class,
                ValueClass::Integer
                    | ValueClass::Decimal
                    | ValueClass::Bool
                    | ValueClass::Uuid
                    | ValueClass::Text
                    | ValueClass::Temporal
            ))
}

fn pg_optional_string(row: &Row, name: &str) -> Result<Option<String>, String> {
    row.try_get::<_, Option<String>>(name)
        .map_err(|err| err.to_string())
}

async fn resolve_editability(
    client: &Client,
    sql: &str,
    provenance: Option<&[ColumnProvenance]>,
) -> (Editability, bool) {
    if let Err(reason) = single_table_select(sql, Dialect::Postgres) {
        return (Editability::Unavailable(reason), true);
    }
    let Some(provenance) = provenance else {
        return (
            Editability::Unavailable("column provenance is unavailable for this query".to_string()),
            true,
        );
    };

    let mut table_oid: Option<u32> = None;
    for column in provenance {
        if let Some(oid) = column.table_oid {
            match table_oid {
                None => table_oid = Some(oid),
                Some(existing) if existing != oid => {
                    return (
                        Editability::Unavailable(
                            "query selects columns from more than one table".to_string(),
                        ),
                        true,
                    );
                }
                _ => {}
            }
        }
    }
    let Some(table_oid) = table_oid else {
        return (
            Editability::Unavailable("query does not select columns from a table".to_string()),
            true,
        );
    };

    let rows = match tokio::time::timeout(
        EDIT_META_TIMEOUT,
        client.query(metadata::EDIT_TABLE, &[&table_oid]),
    )
    .await
    {
        Err(_) => {
            return (
                Editability::Unavailable("edit metadata lookup timed out".to_string()),
                false,
            );
        }
        Ok(Err(err)) => {
            let healthy = err.as_db_error().is_some() && !client.is_closed();
            return (
                Editability::Unavailable(map_pg_error(err).to_string()),
                healthy,
            );
        }
        Ok(Ok(rows)) => rows,
    };

    match build_pg_target(table_oid, provenance, rows) {
        Ok(target) => (Editability::Editable(Arc::new(target)), true),
        Err(reason) => (Editability::Unavailable(reason), true),
    }
}

fn build_pg_target(
    table_oid: u32,
    provenance: &[ColumnProvenance],
    rows: Vec<Row>,
) -> Result<EditTarget, String> {
    if rows.is_empty() {
        return Err("table was not found in the catalog".to_string());
    }

    let first = &rows[0];
    let relkind = pg_optional_string(first, "relkind")?.unwrap_or_default();
    if !matches!(relkind.as_str(), "r" | "p") {
        return Err("only ordinary and partitioned tables are editable".to_string());
    }
    let schema_name = pg_optional_string(first, "schema_name")?
        .ok_or_else(|| "table schema metadata is unavailable".to_string())?;
    let table_name = pg_optional_string(first, "table_name")?
        .ok_or_else(|| "table name metadata is unavailable".to_string())?;

    let mut catalog_columns = Vec::new();
    for row in &rows {
        let Some(attnum) = row
            .try_get::<_, Option<i16>>("attnum")
            .map_err(|err| err.to_string())?
        else {
            continue;
        };
        let attname = pg_optional_string(row, "attname")?.unwrap_or_default();
        let sql_type = pg_optional_string(row, "type_name")?.unwrap_or_default();
        let not_null = row
            .try_get::<_, Option<bool>>("not_null")
            .map_err(|err| err.to_string())?
            .unwrap_or(true);
        let nullable = !not_null;
        let typtype = pg_optional_string(row, "typtype")?.unwrap_or_default();
        let typname = pg_optional_string(row, "typname")?.unwrap_or_default();
        let typelem = row
            .try_get::<_, Option<u32>>("typelem")
            .map_err(|err| err.to_string())?
            .unwrap_or(0);
        let generated = pg_optional_string(row, "generated")?.unwrap_or_default();
        let identity = pg_optional_string(row, "identity")?.unwrap_or_default();
        let is_primary_key = row
            .try_get::<_, Option<bool>>("is_primary_key")
            .map_err(|err| err.to_string())?
            .unwrap_or(false);

        let is_array = typname.starts_with('_') || (typtype == "b" && typelem != 0);
        let class = classify_pg_type(&typtype, &typname, is_array);
        let comparable = !matches!(
            typname.as_str(),
            "float4" | "float8" | "json" | "jsonb" | "xml" | "money"
        );
        let editable = if is_primary_key {
            Err("primary key columns cannot be edited".to_string())
        } else if !generated.is_empty() {
            Err("generated columns cannot be edited".to_string())
        } else if !identity.is_empty() {
            Err("identity columns cannot be edited".to_string())
        } else if typtype == "d" {
            Err("domain columns cannot be edited".to_string())
        } else if typtype == "c" {
            Err("composite columns cannot be edited".to_string())
        } else if is_array {
            Err("array columns cannot be edited".to_string())
        } else if typname == "bytea" {
            Err("binary columns cannot be edited".to_string())
        } else if !pg_type_editable(&typtype, &typname) {
            Err(format!("columns of type '{typname}' are not editable"))
        } else {
            Ok(())
        };

        catalog_columns.push(PgColumnCatalog {
            attnum,
            name: attname,
            sql_type,
            nullable,
            typtype,
            typname,
            is_primary_key,
            class,
            editable,
            comparable,
        });
    }

    let primary_keys: Vec<&PgColumnCatalog> = catalog_columns
        .iter()
        .filter(|column| column.is_primary_key)
        .collect();
    if primary_keys.is_empty() {
        return Err("table has no primary key".to_string());
    }

    let by_attnum: HashMap<i16, usize> = catalog_columns
        .iter()
        .enumerate()
        .map(|(index, column)| (column.attnum, index))
        .collect();
    let mut occurrences: HashMap<i16, usize> = HashMap::new();
    for column in provenance {
        if column.table_oid == Some(table_oid)
            && let Some(column_id) = column.column_id
        {
            *occurrences.entry(column_id).or_default() += 1;
        }
    }

    let mut key = Vec::with_capacity(primary_keys.len());
    for primary_key in &primary_keys {
        if !pg_pk_type_allowed(primary_key) {
            return Err(format!(
                "primary key column '{}' has an unsupported type '{}'",
                primary_key.name, primary_key.sql_type
            ));
        }
        let position = provenance.iter().position(|column| {
            column.table_oid == Some(table_oid) && column.column_id == Some(primary_key.attnum)
        });
        let Some(position) = position else {
            return Err(format!(
                "primary key column '{}' is not included in the result set",
                primary_key.name
            ));
        };
        key.push(position);
    }

    let mut columns = Vec::with_capacity(provenance.len());
    for column in provenance {
        let info = if column.table_oid == Some(table_oid) {
            column
                .column_id
                .and_then(|column_id| by_attnum.get(&column_id).copied())
                .map(|index| (&catalog_columns[index], catalog_columns[index].attnum))
        } else {
            None
        };
        match info {
            Some((info, attnum)) => {
                let mut editable = info.editable.clone();
                if occurrences.get(&attnum).copied().unwrap_or(0) > 1 {
                    editable = Err("column appears more than once in the result set".to_string());
                }
                columns.push(Some(EditColumn {
                    name: info.name.clone(),
                    sql_type: info.sql_type.clone(),
                    class: info.class,
                    nullable: info.nullable,
                    editable,
                    comparable: info.comparable,
                }));
            }
            None => columns.push(None),
        }
    }

    Ok(EditTarget {
        dialect: Dialect::Postgres,
        database: None,
        schema: schema_name,
        table: table_name,
        columns,
        key,
    })
}

#[cfg(test)]
mod tests {
    use kestrel_core::{Environment, SecretKey};

    use super::*;

    fn profile(auth: AuthMethod, read_only: bool) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "primary",
            ServiceKind::Postgres,
            Environment::Dev,
            "localhost",
            auth,
        );
        profile.read_only = read_only;
        profile
    }

    #[test]
    fn maps_sqlstates_to_error_variants() {
        assert!(matches!(map_sqlstate("28P01"), CoreError::Auth(_)));
        assert!(matches!(map_sqlstate("28000"), CoreError::Auth(_)));
        assert!(matches!(map_sqlstate("57014"), CoreError::Cancelled));
        assert!(matches!(
            map_sqlstate("25006"),
            CoreError::ReadOnlyViolation(_)
        ));
        assert!(matches!(map_sqlstate("42P01"), CoreError::Query(_)));
        assert!(matches!(map_sqlstate("08006"), CoreError::Query(_)));
    }

    #[test]
    fn factory_kind_and_support() {
        let factory = PostgresProviderFactory;
        assert_eq!(factory.kind(), ServiceKind::Postgres);

        let credentials = AuthMethod::Credentials {
            username: "kestrel".to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        };
        assert!(factory.supports(&profile(credentials, false)));
        assert!(!factory.supports(&profile(AuthMethod::WindowsAuth, true)));

        let mut mssql = profile(AuthMethod::WindowsAuth, false);
        mssql.kind = ServiceKind::Mssql;
        assert!(!factory.supports(&mssql));
    }

    #[test]
    fn tls_setup_maps_profile_modes() {
        assert!(matches!(
            TlsSetup::for_mode(ProfileTlsMode::Disable).unwrap(),
            TlsSetup::None
        ));
        assert!(matches!(
            TlsSetup::for_mode(ProfileTlsMode::Prefer).unwrap(),
            TlsSetup::Rustls(_)
        ));
        assert!(matches!(
            TlsSetup::for_mode(ProfileTlsMode::Require).unwrap(),
            TlsSetup::Rustls(_)
        ));

        // VerifyFull needs a platform root store. It may fail in minimal environments, but it
        // must never silently downgrade to plaintext.
        match TlsSetup::for_mode(ProfileTlsMode::VerifyFull) {
            Ok(TlsSetup::Rustls(_)) => {}
            Ok(TlsSetup::None) => panic!("verify-full must never disable TLS"),
            Err(err) => assert!(matches!(err, CoreError::Internal(_)), "{err:?}"),
        }
    }

    #[test]
    fn row_limit_bounds_are_documented() {
        assert_eq!(DEFAULT_MAX_ROWS, 5_000);
        assert_eq!(MAX_ROWS_LIMIT, 100_000);
    }

    #[test]
    fn portal_limit_accepts_single_read_only_statements() {
        for sql in [
            "SELECT * FROM users",
            "  -- leading comment\nSELECT 1",
            "/* leading */ WITH recent AS (SELECT 1) SELECT * FROM recent",
            "TABLE users",
            "VALUES (1), (2)",
            "SELECT 1;",
            "SELECT ';' AS separator",
            "SELECT $$a;b$$ AS body",
            "SELECT 1 /* ; */",
        ] {
            assert!(can_use_portal_limit(sql, 500), "{sql:?}");
        }
    }

    #[test]
    fn portal_limit_rejects_writes_multi_statements_and_zero_limit() {
        assert!(!can_use_portal_limit("SELECT * FROM users", 0));
        assert!(!can_use_portal_limit("SELECT 1; SELECT 2", 500));
        assert!(!can_use_portal_limit("SELECT 1; -- comment\nSELECT 2", 500));
        assert!(!can_use_portal_limit(
            "INSERT INTO users (name) VALUES ('a') RETURNING id",
            500
        ));
        assert!(!can_use_portal_limit(
            "UPDATE users SET active = true RETURNING id",
            500
        ));
        assert!(!can_use_portal_limit("DELETE FROM users", 500));
        assert!(!can_use_portal_limit("CREATE TABLE t (id int)", 500));
        assert!(!can_use_portal_limit("SELECT 1 FOR UPDATE", 500));
        assert!(!can_use_portal_limit("-- only a comment", 500));
        assert!(!can_use_portal_limit("", 500));
    }

    #[test]
    fn cursor_in_transaction_accepts_cursor_capable_queries() {
        for sql in [
            "SELECT 1",
            "SELECT * FROM users",
            "  -- leading comment\nSELECT 1",
            "/* leading */ SELECT 1",
            "WITH recent AS (SELECT 1) SELECT * FROM recent",
            "TABLE users",
            "VALUES (1), (2)",
            "/* comment */ VALUES (1)",
        ] {
            assert!(can_use_cursor_in_transaction(sql), "{sql:?}");
        }
    }

    #[test]
    fn cursor_in_transaction_rejects_non_cursor_statements() {
        for sql in [
            "SHOW server_version",
            "EXPLAIN SELECT 1",
            "/* comment */ SHOW timezone",
            "INSERT INTO users (name) VALUES ('a')",
            "UPDATE users SET active = true",
            "DELETE FROM users",
            "BEGIN",
            "COMMIT",
            "ROLLBACK",
            "",
            "-- only a comment",
        ] {
            assert!(!can_use_cursor_in_transaction(sql), "{sql:?}");
        }
    }

    #[test]
    fn editability_whitelist_matches_decodable_types() {
        for (typtype, typname) in [
            ("b", "bool"),
            ("b", "int4"),
            ("b", "numeric"),
            ("b", "text"),
            ("b", "varchar"),
            ("b", "jsonb"),
            ("b", "uuid"),
            ("b", "date"),
            ("b", "timestamp"),
            ("b", "timestamptz"),
            ("b", "interval"),
            ("b", "inet"),
            ("e", "mood"),
        ] {
            assert!(
                pg_type_editable(typtype, typname),
                "{typname} should be editable"
            );
        }
        for (typtype, typname) in [
            ("b", "timetz"),
            ("b", "money"),
            ("b", "macaddr"),
            ("b", "macaddr8"),
            ("b", "int4range"),
            ("b", "tsrange"),
            ("b", "bit"),
            ("b", "varbit"),
            ("b", "char"),
            ("b", "point"),
            ("b", "tsvector"),
        ] {
            assert!(
                !pg_type_editable(typtype, typname),
                "{typname} must not be editable"
            );
        }
    }

    #[test]
    fn primary_key_rejects_timetz() {
        let column = |typtype: &str, typname: &str, class: ValueClass| PgColumnCatalog {
            attnum: 1,
            name: "key".to_string(),
            sql_type: typname.to_string(),
            nullable: false,
            typtype: typtype.to_string(),
            typname: typname.to_string(),
            is_primary_key: true,
            class,
            editable: Ok(()),
            comparable: true,
        };
        assert!(!pg_pk_type_allowed(&column(
            "b",
            "timetz",
            ValueClass::Temporal
        )));
        assert!(pg_pk_type_allowed(&column("b", "uuid", ValueClass::Uuid)));
        assert!(pg_pk_type_allowed(&column(
            "b",
            "int4",
            ValueClass::Integer
        )));
        assert!(pg_pk_type_allowed(&column("e", "mood", ValueClass::Text)));
    }

    #[test]
    fn statement_timeout_is_clamped_and_never_zero() {
        assert_eq!(statement_timeout_millis(Duration::from_millis(0)), 1);
        assert_eq!(statement_timeout_millis(Duration::from_millis(250)), 250);
        assert_eq!(statement_timeout_millis(Duration::from_secs(60)), 60_000);
        assert_eq!(
            statement_timeout_millis(Duration::from_secs(365 * 24 * 60 * 60)),
            i32::MAX as u64
        );
    }

    #[test]
    fn parameters_are_text_encoded() {
        let value = CellValue::Int(42);
        let param = Param(&value);
        let mut buffer = BytesMut::new();
        assert!(matches!(
            param.to_sql(&Type::INT4, &mut buffer),
            Ok(IsNull::No)
        ));
        assert_eq!(&buffer[..], b"42");
        assert!(matches!(param.encode_format(&Type::INT4), Format::Text));

        let null = CellValue::Null;
        let param = Param(&null);
        let mut buffer = BytesMut::new();
        assert!(matches!(
            param.to_sql(&Type::INT4, &mut buffer),
            Ok(IsNull::Yes)
        ));
        assert!(buffer.is_empty());
    }

    #[test]
    fn parameter_debug_never_prints_values() {
        let value = CellValue::text("super-secret");
        let debug = format!("{:?}", Param(&value));
        assert_eq!(debug, "text");
        assert!(!debug.contains("secret"));
    }

    fn offline(read_only: bool) -> PostgresProvider {
        let auth = AuthMethod::Credentials {
            username: "postgres".to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        };
        let profile = profile(auth, read_only);
        let config = crate::config::build_config(&profile, None).expect("config must build");
        let shared = Arc::new(Shared {
            id: profile.id,
            read_only,
            closed: AtomicBool::new(false),
            config,
            tls: TlsSetup::None,
            meta: Mutex::new(None),
            sessions: std::sync::Mutex::new(Vec::new()),
        });
        let exec = Arc::new(Mutex::new(None));
        shared.register_session(&exec);
        PostgresProvider { shared, exec }
    }

    #[test]
    fn open_session_shares_shared_state_with_distinct_exec_slot() {
        let provider = Arc::new(offline(false));
        let session = provider.new_session();

        assert!(
            Arc::ptr_eq(&provider.shared, &session.shared),
            "sessions must share catalog, settings and shutdown state"
        );
        assert!(
            !Arc::ptr_eq(&provider.exec, &session.exec),
            "each session must own its execution connection slot"
        );
        let slots: Vec<_> = provider.shared.live_sessions();
        assert_eq!(slots.len(), 2);
        assert_eq!(
            slots
                .iter()
                .filter(|slot| Arc::ptr_eq(slot, &provider.exec))
                .count(),
            1
        );
        assert!(slots.iter().any(|slot| Arc::ptr_eq(slot, &session.exec)));
    }

    #[tokio::test]
    async fn read_only_sessions_reject_writes() {
        let provider = Arc::new(offline(true));
        let session = provider.clone().open_session().expect("postgres sessions");
        let err = session
            .execute(QueryRequest::new("DELETE FROM users"))
            .await
            .expect_err("read-only sessions must reject writes");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)), "{err:?}");
    }

    #[tokio::test]
    async fn disconnect_closes_existing_sessions_and_blocks_new_ones() {
        let provider = Arc::new(offline(false));
        let existing = provider.clone().open_session().expect("postgres sessions");
        provider.disconnect().await.expect("disconnect");

        assert!(matches!(
            existing.execute(QueryRequest::new("SELECT 1")).await,
            Err(CoreError::Connection(_))
        ));
        let late = provider
            .clone()
            .open_session()
            .expect("postgres sessions still answer lazily");
        assert!(matches!(
            late.execute(QueryRequest::new("SELECT 1")).await,
            Err(CoreError::Connection(_))
        ));
        assert!(matches!(
            provider.test_connection().await,
            Err(CoreError::Connection(_))
        ));
    }

    #[tokio::test]
    async fn disconnect_clears_idle_siblings_while_waiting_for_busy_sessions() {
        let provider = Arc::new(offline(false));
        let busy = provider.new_session();
        let idle = provider.new_session();
        let busy_guard = busy.exec.lock().await;

        let mut disconnect = {
            let provider = Arc::clone(&provider);
            tokio::spawn(async move { provider.disconnect().await })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            !disconnect.is_finished(),
            "disconnect must wait for the busy session"
        );
        let idle_guard = idle
            .exec
            .try_lock()
            .expect("idle sibling slot must not be held while waiting");
        assert!(
            idle_guard.is_none(),
            "idle sibling session must be cleared before waiting for busy sessions"
        );
        drop(idle_guard);

        drop(busy_guard);
        tokio::time::timeout(Duration::from_secs(1), &mut disconnect)
            .await
            .expect("disconnect must finish once the busy session is released")
            .expect("disconnect task")
            .expect("disconnect");

        for session in [busy, idle] {
            assert!(matches!(
                session.execute(QueryRequest::new("SELECT 1")).await,
                Err(CoreError::Connection(message)) if message == "disconnected"
            ));
        }
        assert!(matches!(
            provider.test_connection().await,
            Err(CoreError::Connection(message)) if message == "disconnected"
        ));
    }

    #[test]
    fn dropped_sessions_are_pruned_from_the_registry() {
        let provider = Arc::new(offline(false));
        assert_eq!(provider.shared.live_sessions().len(), 1);

        let session = provider.new_session();
        assert_eq!(provider.shared.live_sessions().len(), 2);
        drop(session);

        let replacement = provider.new_session();
        assert_eq!(
            provider.shared.live_sessions().len(),
            2,
            "dead session weak references must be pruned when a new session opens"
        );
        assert_eq!(provider.shared.live_sessions().len(), 2);
        drop(replacement);
    }

    fn empty_batch(read_only: bool) -> EditBatch {
        EditBatch {
            target: Arc::new(EditTarget {
                dialect: Dialect::Postgres,
                database: None,
                schema: "public".to_string(),
                table: "users".to_string(),
                columns: Vec::new(),
                key: Vec::new(),
            }),
            rows: Vec::new(),
            read_only,
        }
    }

    #[tokio::test]
    async fn read_only_provider_rejects_apply_edits_before_connecting() {
        let provider = offline(true);
        let err = provider
            .apply_edits(empty_batch(false))
            .await
            .expect_err("read-only providers must reject edits");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
    }

    #[tokio::test]
    async fn read_only_batch_rejects_apply_edits_before_connecting() {
        let provider = offline(false);
        let err = provider
            .apply_edits(empty_batch(true))
            .await
            .expect_err("read-only batches must be rejected");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
    }

    #[tokio::test]
    async fn read_only_provider_rejects_role_changes_before_connecting() {
        let provider = offline(true);
        let change = RoleChange {
            original: None,
            desired: kestrel_core::RoleSpec {
                name: "new_role".to_string(),
                comment: None,
                attributes: kestrel_core::RoleAttributes::default(),
                grants: std::collections::BTreeMap::new(),
            },
            password: None,
        };
        let err = provider
            .apply_role_change(change)
            .await
            .expect_err("read-only providers must reject role changes");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)), "{err:?}");
    }

    #[tokio::test]
    async fn invalid_role_change_is_rejected_before_connecting() {
        let provider = offline(false);
        let change = RoleChange {
            original: None,
            desired: kestrel_core::RoleSpec {
                name: "pg_forbidden".to_string(),
                comment: None,
                attributes: kestrel_core::RoleAttributes::default(),
                grants: std::collections::BTreeMap::new(),
            },
            password: None,
        };
        let err = provider
            .apply_role_change(change)
            .await
            .expect_err("invalid role change must be rejected");
        assert!(matches!(err, CoreError::Query(_)), "{err:?}");
    }

    #[test]
    fn sql_admin_capability_exposes_postgres_object_kinds() {
        let provider = Arc::new(offline(false));
        let admin = provider
            .clone()
            .as_sql_admin()
            .expect("postgres must expose sql admin");
        assert_eq!(
            admin.admin_object_kinds(),
            &[AdminObjectKind::Roles, AdminObjectKind::Tablespaces]
        );
        assert!(provider.as_sql_admin().is_some());
    }

    #[test]
    fn build_explain_sql_wraps_statement_for_both_modes() {
        assert_eq!(
            build_explain_sql("SELECT 1", ExplainMode::Estimated),
            "EXPLAIN (FORMAT JSON, VERBOSE)\nSELECT 1"
        );
        assert_eq!(
            build_explain_sql("DELETE FROM users WHERE id = $1", ExplainMode::Actual),
            "EXPLAIN (ANALYZE, BUFFERS, VERBOSE, FORMAT JSON)\nDELETE FROM users WHERE id = $1"
        );
    }

    #[tokio::test]
    async fn explain_guard_failures_are_rejected_before_connecting() {
        let provider = offline(false);
        let err = provider
            .explain(ExplainRequest::new("   \n", ExplainMode::Estimated))
            .await
            .expect_err("empty SQL must be rejected");
        assert!(matches!(err, CoreError::Query(_)), "{err:?}");

        let err = provider
            .explain(ExplainRequest::new(
                "/* lead */ EXPLAIN EXPLAIN SELECT 1",
                ExplainMode::Estimated,
            ))
            .await
            .expect_err("leading EXPLAIN must be rejected");
        assert!(matches!(err, CoreError::Query(_)), "{err:?}");
        assert!(err.to_string().contains("EXPLAIN"), "{err}");

        let read_only = offline(true);
        let err = read_only
            .explain(ExplainRequest::new(
                "DELETE FROM users",
                ExplainMode::Actual,
            ))
            .await
            .expect_err("actual DML must be rejected on a read-only provider");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)), "{err:?}");

        let err = provider
            .explain(
                ExplainRequest::new("DELETE FROM users", ExplainMode::Actual).with_read_only(true),
            )
            .await
            .expect_err("actual DML must be rejected on a read-only request");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)), "{err:?}");
    }

    #[tokio::test]
    async fn explain_pre_cancelled_request_is_rejected_before_connecting() {
        let provider = offline(false);
        let token = kestrel_core::CancellationToken::new();
        token.cancel();
        let err = provider
            .explain(ExplainRequest::new("SELECT 1", ExplainMode::Estimated).with_cancel(token))
            .await
            .expect_err("cancelled explain request must not connect");
        assert!(matches!(err, CoreError::Cancelled), "{err:?}");
    }

    #[test]
    fn default_database_permission_error_is_detected_and_annotated() {
        let denied = CoreError::Query(
            "permission denied for database \"postgres\" (SQLSTATE 42501)".to_string(),
        );
        assert!(is_default_db_permission_error(&denied));

        let annotated = default_db_permission_hint(denied);
        assert!(matches!(annotated, CoreError::Auth(_)));
        let text = annotated.to_string();
        assert!(text.contains("SQLSTATE 42501"), "{text}");
        assert!(text.contains("Database field"), "{text}");

        let other = CoreError::Query("database \"foo\" does not exist (SQLSTATE 3D000)".into());
        assert!(!is_default_db_permission_error(&other));
    }
}
