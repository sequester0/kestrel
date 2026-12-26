//! `tiberius` backed [`SqlProvider`] implementation.
//!
//! The provider keeps an eager catalog connection (`meta`) and one lazily opened execution
//! connection per session (`exec`), each serialized behind its own mutex. Read-only mode is
//! enforced twice: the T-SQL string guard runs before any I/O and, when active, each batch
//! executes inside an `XACT_ABORT` transaction that is always rolled back.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::TryStreamExt as _;
use kestrel_core::{
    CancellationToken, CellValue, ColumnMeta, ConnectionProfile, ConnectionProvider, CoreError,
    CoreResult, DiagramSchema, DiagramScope, Dialect, EditBatch, EditColumn, EditOutcome,
    EditTarget, Editability, ExecutionPlan, ExplainMode, ExplainRequest, MAX_DIAGRAM_TABLES,
    ObjectDetails, ParsedTable, PlanFormat, PlanWarning, ProviderFactory, QueryRequest, RoutineRef,
    RowEdit, SecretStore, SequenceRef, ServiceKind, Severity, SqlAdminProvider, SqlProvider,
    TableRef, TabularResult, ValueClass, WarningKind, build_update, ensure_explainable,
    ensure_writable, mssql_convert_expression, parse_mssql_showplans, parse_object_name,
    quote_tsql_ident, raw_only_plan, single_table_select, sql_guard, validate_batch,
};
use tiberius::{Config, QueryItem, QueryStream, Row, ToSql};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::config::build_config;
use crate::conn::{self, MssqlClient};
use crate::decode::{column_type_name, decode};
use crate::diagram;
use crate::metadata;
use crate::object_info;

/// Default row limit traditionally shown by clients when no limit is chosen.
///
/// Providers treat an unspecified `max_rows` as "all rows" bounded by [`MAX_ROWS_LIMIT`].
pub const DEFAULT_MAX_ROWS: usize = 5_000;

/// Hard upper bound for requested row limits.
pub const MAX_ROWS_LIMIT: usize = 100_000;

/// Deadline for catalog and connectivity queries.
const META_TIMEOUT: Duration = Duration::from_secs(15);

/// Overall deadline for resolving inline-edit metadata after a successful query.
const EDIT_META_TIMEOUT: Duration = Duration::from_secs(5);

/// Overall deadline for applying an inline edit batch and committing it.
const EDIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default overall deadline for an execution-plan request without an explicit timeout.
const EXPLAIN_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum number of Showplan XML documents collected for one explain request.
const EXPLAIN_MAX_DOCUMENTS: usize = 50;

/// Maximum total raw bytes collected for Showplan XML documents.
const EXPLAIN_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Plan-level warning attached when the Showplan output was capped.
const EXPLAIN_TRUNCATED_MESSAGE: &str =
    "Execution plan output was truncated at limit (50 statements / 16 MiB)";

/// Column name SQL Server uses for Showplan XML result sets.
const SHOWPLAN_COLUMN_NAME: &str = "Microsoft SQL Server 2005 XML Showplan";

/// SQL Server error code for a missing SHOWPLAN permission.
const SHOWPLAN_DENIED_ERROR: u32 = 262;

/// Batch enabling estimated Showplan output for the rest of the session.
const ESTIMATED_EXPLAIN_SETUP_BATCH: &str = "SET SHOWPLAN_XML ON";

/// Batch opening a rollback-only transaction for an actual Showplan request.
const ACTUAL_EXPLAIN_SETUP_BATCH: &str = "SET XACT_ABORT ON; BEGIN TRAN;";

/// Batch enabling actual execution plan output for the rest of the session.
const ACTUAL_EXPLAIN_STATISTICS_BATCH: &str = "SET STATISTICS XML ON";

/// Best-effort rollback batch for an actual Showplan request.
const ACTUAL_EXPLAIN_ROLLBACK_BATCH: &str = "IF @@TRANCOUNT > 0 ROLLBACK TRAN";

/// Session setup shared by every inline-edit transaction.
const EDIT_SETUP_BATCH: &str = "\
SET DATEFORMAT ymd;
SET XACT_ABORT ON;
SET NOCOUNT ON;
SET LOCK_TIMEOUT 5000;
BEGIN TRAN;";

/// State shared by the base provider and every per-tab execution session it opens.
struct Shared {
    id: Uuid,
    read_only: bool,
    closed: AtomicBool,
    config: Config,
    meta: Mutex<Option<MssqlClient>>,
    sessions: std::sync::Mutex<Vec<Weak<Mutex<Option<MssqlClient>>>>>,
}

impl Shared {
    fn register_session(&self, slot: &Arc<Mutex<Option<MssqlClient>>>) {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions.retain(|session| session.strong_count() > 0);
        sessions.push(Arc::downgrade(slot));
    }

    fn live_sessions(&self) -> Vec<Arc<Mutex<Option<MssqlClient>>>> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions.retain(|session| session.strong_count() > 0);
        sessions.iter().filter_map(Weak::upgrade).collect()
    }
}

async fn close_client(client: MssqlClient) {
    if let Err(err) = client.close().await {
        tracing::debug!("failed to close the MSSQL connection cleanly: {err}");
    }
}

/// Microsoft SQL Server connection provider.
pub struct MssqlProvider {
    shared: Arc<Shared>,
    exec: Arc<Mutex<Option<MssqlClient>>>,
}

impl MssqlProvider {
    fn from_parts(id: Uuid, read_only: bool, config: Config, client: Option<MssqlClient>) -> Self {
        let shared = Arc::new(Shared {
            id,
            read_only,
            closed: AtomicBool::new(false),
            config,
            meta: Mutex::new(client),
            sessions: std::sync::Mutex::new(Vec::new()),
        });
        let exec = Arc::new(Mutex::new(None));
        shared.register_session(&exec);
        Self { shared, exec }
    }

    fn new_session(self: &Arc<Self>) -> Arc<Self> {
        let exec = Arc::new(Mutex::new(None));
        self.shared.register_session(&exec);
        Arc::new(Self {
            shared: Arc::clone(&self.shared),
            exec,
        })
    }

    /// Opens a provider and connects eagerly so configuration errors surface immediately.
    pub async fn open(config: Config, id: Uuid, read_only: bool) -> CoreResult<Self> {
        let client = conn::connect(&config).await?;
        Ok(Self::from_parts(id, read_only, config, Some(client)))
    }

    /// Opens a provider from an already built `tiberius` configuration.
    ///
    /// This constructor exists for integration tests and tooling that resolves credentials
    /// itself; [`MssqlProviderFactory`] is the production entry point.
    pub async fn connect_with_config(config: Config, read_only: bool) -> CoreResult<Self> {
        Self::open(config, Uuid::new_v4(), read_only).await
    }

    fn ensure_open(&self) -> CoreResult<()> {
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(CoreError::Connection("disconnected".to_string()));
        }
        Ok(())
    }

    async fn ensure_client<'a>(
        &self,
        slot: &'a mut Option<MssqlClient>,
    ) -> CoreResult<&'a mut MssqlClient> {
        if slot.is_none() {
            *slot = Some(conn::connect(&self.shared.config).await?);
        }
        slot.as_mut()
            .ok_or_else(|| CoreError::Internal("missing MSSQL client".to_string()))
    }

    async fn meta_query(&self, sql: &'static str, params: &[&dyn ToSql]) -> CoreResult<Vec<Row>> {
        self.ensure_open()?;
        let mut guard = self.shared.meta.lock().await;
        self.ensure_open()?;

        let local_params: Vec<&dyn ToSql> = params.to_vec();
        let outcome = {
            let client = self.ensure_client(&mut guard).await?;
            tokio::time::timeout(META_TIMEOUT, async {
                let stream = client
                    .query(sql, &local_params)
                    .await
                    .map_err(conn::map_tiberius_error)?;
                stream
                    .into_first_result()
                    .await
                    .map_err(conn::map_tiberius_error)
            })
            .await
        };

        match outcome {
            Ok(result) => {
                if matches!(result, Err(CoreError::Connection(_))) {
                    *guard = None;
                }
                result
            }
            Err(_) => {
                *guard = None;
                Err(CoreError::Timeout)
            }
        }
    }

    pub(crate) async fn admin_query(
        &self,
        sql: &'static str,
        params: &[&dyn ToSql],
    ) -> CoreResult<Vec<Row>> {
        self.ensure_open()?;
        match self.shared.meta.try_lock() {
            Ok(mut guard) => {
                self.ensure_open()?;
                let result = {
                    let client = self.ensure_client(&mut guard).await?;
                    inspect_query_on_client(client, sql, params).await
                };
                if matches!(&result, Err(CoreError::Connection(_) | CoreError::Timeout)) {
                    *guard = None;
                }
                result
            }
            Err(_) => {
                let mut client = self.connect_inspection_client().await?;
                let result = inspect_query_on_client(&mut client, sql, params).await;
                drop(client);
                result
            }
        }
    }

    async fn connect_inspection_client(&self) -> CoreResult<MssqlClient> {
        tokio::time::timeout(META_TIMEOUT, conn::connect(&self.shared.config))
            .await
            .map_err(|_| CoreError::Timeout)?
    }
}

#[async_trait]
impl ConnectionProvider for MssqlProvider {
    fn id(&self) -> Uuid {
        self.shared.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Mssql
    }

    fn read_only(&self) -> bool {
        self.shared.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        self.ensure_open()?;
        let mut guard = self.shared.meta.lock().await;
        self.ensure_open()?;

        let outcome = {
            let client = self.ensure_client(&mut guard).await?;
            tokio::time::timeout(META_TIMEOUT, async {
                let stream = client
                    .simple_query("SELECT 1")
                    .await
                    .map_err(conn::map_tiberius_error)?;
                stream
                    .into_results()
                    .await
                    .map_err(conn::map_tiberius_error)?;
                Ok::<(), CoreError>(())
            })
            .await
        };

        match outcome {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                if matches!(err, CoreError::Connection(_)) {
                    *guard = None;
                }
                Err(err)
            }
            Err(_) => {
                *guard = None;
                Err(CoreError::Timeout)
            }
        }
    }

    async fn disconnect(&self) -> CoreResult<()> {
        self.shared.closed.store(true, Ordering::SeqCst);
        let sessions = self.shared.live_sessions();
        let mut idle_clients = Vec::new();
        let mut busy = Vec::new();
        for slot in sessions {
            match slot.try_lock() {
                Ok(mut guard) => {
                    if let Some(client) = guard.take() {
                        idle_clients.push(client);
                    }
                }
                Err(_) => busy.push(Arc::clone(&slot)),
            };
        }
        for client in idle_clients {
            close_client(client).await;
        }
        let meta_client = match self.shared.meta.try_lock() {
            Ok(mut guard) => guard.take(),
            Err(_) => self.shared.meta.lock().await.take(),
        };
        if let Some(client) = meta_client {
            close_client(client).await;
        }
        for slot in busy {
            let client = {
                let mut guard = slot.lock().await;
                guard.take()
            };
            if let Some(client) = client {
                close_client(client).await;
            }
        }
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
impl SqlProvider for MssqlProvider {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        let rows = self.meta_query(metadata::LIST_DATABASES, &[]).await?;

        rows.into_iter()
            .map(|row| {
                let name: Option<&str> = row.try_get(0).map_err(conn::map_tiberius_error)?;
                name.map(str::to_string).ok_or_else(|| {
                    CoreError::Query("query returned a NULL database name".to_string())
                })
            })
            .collect()
    }

    async fn list_tables(&self, schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
        let schema = schema.map(str::to_string);
        let params: [&dyn ToSql; 1] = [&schema];
        let rows = self.meta_query(metadata::LIST_TABLES, &params).await?;

        rows.into_iter()
            .map(|row| {
                let schema_name: Option<&str> = row
                    .try_get("schema_name")
                    .map_err(conn::map_tiberius_error)?;
                let object_name: Option<&str> = row
                    .try_get("object_name")
                    .map_err(conn::map_tiberius_error)?;
                let object_type: Option<&str> = row
                    .try_get("object_type")
                    .map_err(conn::map_tiberius_error)?;

                let schema_name = schema_name.map(str::to_string).ok_or_else(|| {
                    CoreError::Query("query returned a NULL schema name".to_string())
                })?;
                let object_name = object_name.map(str::to_string).ok_or_else(|| {
                    CoreError::Query("query returned a NULL object name".to_string())
                })?;
                let object_type = object_type.map(str::to_string).ok_or_else(|| {
                    CoreError::Query("query returned a NULL object type".to_string())
                })?;
                let row_count: Option<i64> =
                    row.try_get("row_count").map_err(conn::map_tiberius_error)?;

                Ok(TableRef {
                    schema: Some(schema_name),
                    name: object_name,
                    kind: metadata::object_kind_label(&object_type).to_string(),
                    row_estimate: row_count
                        .filter(|count| *count >= 0)
                        .map(|count| count as u64),
                })
            })
            .collect()
    }

    async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
        let schema = table.schema.clone();
        let params: [&dyn ToSql; 2] = [&table.name, &schema];
        let rows = self.meta_query(metadata::DESCRIBE_TABLE, &params).await?;

        rows.into_iter()
            .map(|row| {
                let name: Option<&str> = row
                    .try_get("column_name")
                    .map_err(conn::map_tiberius_error)?;
                let type_name: Option<&str> =
                    row.try_get("type_name").map_err(conn::map_tiberius_error)?;
                let nullable: Option<bool> = row
                    .try_get("is_nullable")
                    .map_err(conn::map_tiberius_error)?;

                Ok(ColumnMeta {
                    name: name.map(str::to_string).ok_or_else(|| {
                        CoreError::Query("query returned a NULL column name".to_string())
                    })?,
                    type_name: type_name.map(str::to_string),
                    nullable,
                })
            })
            .collect()
    }

    async fn describe_object(&self, name: &str) -> CoreResult<ObjectDetails> {
        let quoted = quote_object_name(name)?;
        self.ensure_open()?;
        match self.shared.meta.try_lock() {
            Ok(mut guard) => {
                self.ensure_open()?;
                let result = {
                    let client = self.ensure_client(&mut guard).await?;
                    describe_object_on_client(client, name, &quoted).await
                };
                if matches!(&result, Err(CoreError::Connection(_) | CoreError::Timeout)) {
                    *guard = None;
                }
                result
            }
            Err(_) => {
                let mut client = self.connect_inspection_client().await?;
                let result = describe_object_on_client(&mut client, name, &quoted).await;
                drop(client);
                result
            }
        }
    }

    async fn load_diagram(&self, scope: DiagramScope) -> CoreResult<DiagramSchema> {
        self.ensure_open()?;
        match self.shared.meta.try_lock() {
            Ok(mut guard) => {
                self.ensure_open()?;
                let result = {
                    let client = self.ensure_client(&mut guard).await?;
                    load_diagram_on_client(client, &scope).await
                };
                if matches!(&result, Err(CoreError::Connection(_) | CoreError::Timeout)) {
                    *guard = None;
                }
                result
            }
            Err(_) => {
                let mut client = self.connect_inspection_client().await?;
                let result = load_diagram_on_client(&mut client, &scope).await;
                drop(client);
                result
            }
        }
    }

    fn open_session(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(self.new_session())
    }

    async fn execute(&self, request: QueryRequest) -> CoreResult<TabularResult> {
        self.ensure_open()?;
        if request
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
        {
            return Err(CoreError::Cancelled);
        }

        // Layer 1: reject write SQL before opening a connection or touching the network.
        let read_only =
            sql_guard::enforce_dialect(&request, self.shared.read_only, sql_guard::Dialect::TSql)?;

        if !request.params.is_empty() {
            return Err(CoreError::Unsupported(
                "parameters are not supported by the MSSQL provider",
            ));
        }

        let batches: Vec<String> = sql_guard::split_batches(&request.sql)
            .into_iter()
            .map(str::to_string)
            .collect();
        if batches.is_empty() {
            return Ok(TabularResult::empty());
        }

        let max_rows = request
            .max_rows
            .map_or(MAX_ROWS_LIMIT, |limit| limit.min(MAX_ROWS_LIMIT));

        let mut guard = self.exec.lock().await;
        // `disconnect()` may have run while we waited for the lock.
        self.ensure_open()?;
        if guard.is_none() {
            *guard = Some(conn::connect(&self.shared.config).await?);
        }
        let client = guard
            .take()
            .ok_or_else(|| CoreError::Internal("missing MSSQL client".to_string()))?;

        let timeout = request.timeout;
        let pipeline = run_pipeline(client, batches, read_only, max_rows);
        let mut guarded = Box::pin(async move {
            match timeout {
                Some(limit) => tokio::time::timeout(limit, pipeline)
                    .await
                    .map_err(|_| CoreError::Timeout),
                None => Ok(pipeline.await),
            }
        });

        let result = tokio::select! {
            result = &mut guarded => result,
            _ = wait_for_cancel(request.cancel.as_ref()) => {
                // Dropping `guarded` drops the in-flight client; the next query reconnects.
                return Err(CoreError::Cancelled);
            }
        };

        match result {
            Ok((mut client, outcome)) => {
                let mut outcome = outcome;
                let mut healthy = true;
                if let Ok(result) = &mut outcome
                    && request.resolve_edit_target
                    && !self.shared.read_only
                {
                    let (editability, resolved_healthy) = match tokio::time::timeout(
                        EDIT_META_TIMEOUT,
                        resolve_editability(&mut client, &request.sql, result.columns.len()),
                    )
                    .await
                    {
                        Ok(outcome) => outcome,
                        Err(_) => (
                            Editability::Unavailable("edit metadata lookup timed out".to_string()),
                            false,
                        ),
                    };
                    result.editability = editability;
                    healthy = resolved_healthy;
                }
                if healthy && !matches!(&outcome, Err(CoreError::Connection(_))) {
                    *guard = Some(client);
                }
                outcome
            }
            // Timed out: the pipeline (and its client) was dropped by `tokio::time::timeout`.
            Err(err) => Err(err),
        }
    }

    async fn explain(&self, req: ExplainRequest) -> CoreResult<ExecutionPlan> {
        self.ensure_open()?;
        if req
            .cancel
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
        {
            return Err(CoreError::Cancelled);
        }
        let effective_read_only = req.effective_read_only(self.shared.read_only);
        // Reject non-explainable SQL before opening a connection or touching the network.
        ensure_explainable(&req.sql, req.mode, effective_read_only, Dialect::TSql)?;

        let deadline = tokio::time::Instant::now() + req.timeout.unwrap_or(EXPLAIN_TIMEOUT);
        // The explain request uses a dedicated connection so session state such as SHOWPLAN_XML
        // ON can never leak into the console's main client.
        let mut client = {
            let connect = conn::connect(&self.shared.config);
            tokio::select! {
                result = connect => result?,
                _ = wait_for_cancel(req.cancel.as_ref()) => return Err(CoreError::Cancelled),
                _ = tokio::time::sleep_until(deadline) => return Err(CoreError::Timeout),
            }
        };

        let collected = {
            let work = run_explain(&mut client, &req);
            tokio::pin!(work);
            tokio::select! {
                result = &mut work => result,
                _ = wait_for_cancel(req.cancel.as_ref()) => Err(CoreError::Cancelled),
                _ = tokio::time::sleep_until(deadline) => Err(CoreError::Timeout),
            }
        };
        // Dropping the dedicated client closes the session; SQL Server rolls back any open
        // transaction when the connection goes away.
        drop(client);

        let CollectedPlans { docs, truncated } = collected?;
        if docs.is_empty() {
            return Err(CoreError::Query(
                "No execution plan was returned for this statement".to_string(),
            ));
        }

        let raw_plan = docs.join("\n");
        let mut plan = match parse_mssql_showplans(&docs) {
            Ok(mut plan) => {
                plan.mode = req.mode;
                plan
            }
            Err(parse_err) => raw_only_plan(
                raw_plan,
                PlanFormat::Xml,
                Dialect::TSql,
                req.mode,
                parse_err.to_string(),
            ),
        };
        if truncated {
            plan.warnings.push(PlanWarning::new(
                WarningKind::Other,
                Severity::Warning,
                EXPLAIN_TRUNCATED_MESSAGE,
            ));
        }
        Ok(plan)
    }

    async fn apply_edits(&self, batch: EditBatch) -> CoreResult<EditOutcome> {
        ensure_writable(self.shared.read_only || batch.read_only)?;
        validate_batch(&batch)?;
        self.ensure_open()?;

        let deadline = tokio::time::Instant::now() + EDIT_TIMEOUT;
        let mut client = tokio::time::timeout_at(deadline, conn::connect(&self.shared.config))
            .await
            .map_err(|_| CoreError::Timeout)??;

        let stream = tokio::time::timeout_at(deadline, client.simple_query(EDIT_SETUP_BATCH))
            .await
            .map_err(|_| CoreError::Timeout)?
            .map_err(conn::map_tiberius_error)?;
        tokio::time::timeout_at(deadline, stream.into_results())
            .await
            .map_err(|_| CoreError::Timeout)?
            .map_err(conn::map_tiberius_error)?;

        let mut outcome_rows = Vec::with_capacity(batch.rows.len());
        for (row_index, row) in batch.rows.iter().enumerate() {
            let statement = build_update(&batch.target, row)?;
            let (update_sql, params) = statement.parameterized();
            let query_sql = format!("{update_sql};\nSELECT CAST(@@ROWCOUNT AS int) AS matched;");
            let mut query = tiberius::Query::new(query_sql);
            for value in &params {
                query.bind(cell_to_param_string(value)?);
            }
            let stream = tokio::time::timeout_at(deadline, query.query(&mut client))
                .await
                .map_err(|_| CoreError::Timeout)?
                .map_err(conn::map_tiberius_error)?;
            let results = tokio::time::timeout_at(deadline, stream.into_results())
                .await
                .map_err(|_| CoreError::Timeout)?
                .map_err(conn::map_tiberius_error)?;
            let matched = results
                .last()
                .and_then(|rows| rows.first())
                .and_then(|row| row.get::<i32, _>(0))
                .ok_or_else(|| CoreError::Query("UPDATE did not return a row count".to_string()))?;
            if matched != 1 {
                best_effort_rollback(&mut client).await;
                return Err(CoreError::EditConflict {
                    row: row_index,
                    matched: u64::try_from(matched).unwrap_or(0),
                });
            }

            let select_sql = build_readback_sql(&batch.target, row)?;
            let mut select_query = tiberius::Query::new(select_sql);
            for value in &row.key {
                select_query.bind(cell_to_param_string(value)?);
            }
            let stream = tokio::time::timeout_at(deadline, select_query.query(&mut client))
                .await
                .map_err(|_| CoreError::Timeout)?
                .map_err(conn::map_tiberius_error)?;
            let rows = tokio::time::timeout_at(deadline, stream.into_first_result())
                .await
                .map_err(|_| CoreError::Timeout)?
                .map_err(conn::map_tiberius_error)?;
            if rows.len() != 1 {
                best_effort_rollback(&mut client).await;
                return Err(CoreError::EditConflict {
                    row: row_index,
                    matched: rows.len() as u64,
                });
            }
            let mut rows = rows.into_iter();
            if let Some(row) = rows.next() {
                outcome_rows.push(decode_row(row));
            }
        }

        let commit = tokio::time::timeout_at(deadline, async {
            let stream = client.simple_query("COMMIT TRAN;").await?;
            stream.into_results().await?;
            Ok::<(), tiberius::error::Error>(())
        })
        .await;

        match commit {
            Err(_) => Err(CoreError::CommitUnknown(
                "timed out while committing the edit transaction; outcome is unknown".to_string(),
            )),
            Ok(Ok(())) => Ok(EditOutcome { rows: outcome_rows }),
            Ok(Err(err)) => {
                if matches!(&err, tiberius::error::Error::Server(_)) {
                    Err(conn::map_tiberius_error(err))
                } else {
                    Err(CoreError::CommitUnknown(format!(
                        "connection lost during COMMIT: {}",
                        conn::map_tiberius_error(err)
                    )))
                }
            }
        }
    }

    fn preview_sql(&self, table: &TableRef, limit: usize) -> String {
        metadata::preview_sql(table, limit)
    }

    async fn list_routines(&self, schema: Option<&str>) -> CoreResult<Vec<RoutineRef>> {
        let schema = schema.map(str::to_string);
        let params: [&dyn ToSql; 1] = [&schema];
        let rows = self.meta_query(metadata::LIST_ROUTINES, &params).await?;
        rows.iter().map(object_info::map_routine_row).collect()
    }

    async fn list_sequences(&self, schema: Option<&str>) -> CoreResult<Vec<SequenceRef>> {
        let schema = schema.map(str::to_string);
        let params: [&dyn ToSql; 1] = [&schema];
        let rows = self.meta_query(metadata::LIST_SEQUENCES, &params).await?;
        rows.iter().map(object_info::map_sequence_row).collect()
    }

    async fn get_routine_definition(&self, routine: &RoutineRef) -> CoreResult<String> {
        self.ensure_open()?;
        match self.shared.meta.try_lock() {
            Ok(mut guard) => {
                self.ensure_open()?;
                let result = {
                    let client = self.ensure_client(&mut guard).await?;
                    get_routine_definition_on_client(client, routine).await
                };
                if matches!(&result, Err(CoreError::Connection(_) | CoreError::Timeout)) {
                    *guard = None;
                }
                result
            }
            Err(_) => {
                let mut client = self.connect_inspection_client().await?;
                let result = get_routine_definition_on_client(&mut client, routine).await;
                drop(client);
                result
            }
        }
    }
}

/// Parses and re-quotes a possibly qualified object name for SQL Server.
fn quote_object_name(name: &str) -> CoreResult<String> {
    if name.trim().is_empty() {
        return Err(CoreError::Query(
            "Object name must not be empty".to_string(),
        ));
    }
    let parts = parse_object_name(name, Dialect::TSql)
        .ok_or_else(|| CoreError::Query(format!("Invalid object name: {name}")))?;
    Ok(parts
        .iter()
        .map(|part| quote_tsql_ident(part))
        .collect::<Vec<_>>()
        .join("."))
}

/// Runs one metadata query on an inspection client with the catalog timeout applied.
async fn inspect_query_on_client(
    client: &mut MssqlClient,
    sql: &str,
    params: &[&dyn ToSql],
) -> CoreResult<Vec<Row>> {
    let local_params: Vec<&dyn ToSql> = params.to_vec();
    let outcome = tokio::time::timeout(META_TIMEOUT, async {
        let stream = client
            .query(sql, &local_params)
            .await
            .map_err(conn::map_tiberius_error)?;
        stream
            .into_first_result()
            .await
            .map_err(conn::map_tiberius_error)
    })
    .await;
    match outcome {
        Ok(result) => result,
        Err(_) => Err(CoreError::Timeout),
    }
}

/// Rejects three-part object names that target a database other than the current session's.
fn validate_object_database(
    parts: &[String],
    current_database: Option<&str>,
    raw_name: &str,
) -> CoreResult<()> {
    let [database, _, _] = parts else {
        return Ok(());
    };
    let Some(current_database) = current_database.filter(|name| !name.trim().is_empty()) else {
        return Err(CoreError::Query(format!(
            "Cannot verify the target database of {raw_name}: DB_NAME() returned no database"
        )));
    };
    if database.eq_ignore_ascii_case(current_database) {
        return Ok(());
    }
    Err(CoreError::Query(format!(
        "Cross-database object inspection is not supported: {raw_name} targets database \
         {database} but the session is connected to {current_database}"
    )))
}

/// Implements `describe_object` against one selected client.
async fn describe_object_on_client(
    client: &mut MssqlClient,
    name: &str,
    quoted: &str,
) -> CoreResult<ObjectDetails> {
    let parts = parse_object_name(name, Dialect::TSql)
        .ok_or_else(|| CoreError::Query(format!("Invalid object name: {name}")))?;
    let resolved = inspect_query_on_client(client, metadata::RESOLVE_OBJECT, &[&quoted]).await?;
    let resolved_row = resolved.first();
    let current_database: Option<String> = match resolved_row {
        Some(row) => {
            let name: Option<&str> = row
                .try_get("database_name")
                .map_err(conn::map_tiberius_error)?;
            name.map(str::to_string)
        }
        None => None,
    };
    validate_object_database(&parts, current_database.as_deref(), name)?;
    let object_id: Option<i32> = match resolved_row {
        Some(row) => row.try_get("object_id").map_err(conn::map_tiberius_error)?,
        None => None,
    };
    let Some(object_id) = object_id else {
        return Err(CoreError::Query(format!("Object not found: {name}")));
    };

    let header_rows =
        inspect_query_on_client(client, metadata::OBJECT_HEADER, &[&object_id]).await?;
    let Some(header_row) = header_rows.first() else {
        return Err(CoreError::Query(format!("Object not found: {name}")));
    };
    let header = object_info::map_header_row(header_row)?;

    let columns = inspect_query_on_client(client, metadata::OBJECT_COLUMNS, &[&object_id])
        .await?
        .iter()
        .map(object_info::map_column_row)
        .collect::<CoreResult<Vec<_>>>()?;

    let index_parts = inspect_query_on_client(client, metadata::OBJECT_INDEXES, &[&object_id])
        .await?
        .iter()
        .map(object_info::map_index_part)
        .collect::<CoreResult<Vec<_>>>()?;
    let indexes = object_info::group_index_parts(&index_parts);

    let fk_parts = inspect_query_on_client(client, metadata::OBJECT_FOREIGN_KEYS, &[&object_id])
        .await?
        .iter()
        .map(object_info::map_foreign_key_part)
        .collect::<CoreResult<Vec<_>>>()?;
    let (foreign_keys, referenced_by) = object_info::group_foreign_keys(&fk_parts);

    let row_count_rows =
        inspect_query_on_client(client, metadata::OBJECT_ROW_COUNT, &[&object_id]).await?;
    let row_estimate = match row_count_rows.first() {
        Some(row) => object_info::map_row_count(row)?,
        None => None,
    };

    let triggers = load_triggers_on_client(client, object_id, name).await?;

    Ok(ObjectDetails {
        schema: header.schema,
        name: header.name,
        kind: header.kind,
        columns,
        indexes,
        foreign_keys,
        referenced_by,
        row_estimate,
        triggers,
    })
}

/// Loads triggers for one object, falling back to an empty list when catalog access is denied.
async fn load_triggers_on_client(
    client: &mut MssqlClient,
    object_id: i32,
    name: &str,
) -> CoreResult<Vec<kestrel_core::TriggerInfo>> {
    let result =
        match inspect_query_on_client(client, metadata::OBJECT_TRIGGERS, &[&object_id]).await {
            Ok(rows) => rows
                .iter()
                .map(object_info::map_trigger_row)
                .collect::<CoreResult<Vec<_>>>(),
            Err(err) => Err(err),
        };
    match result {
        Ok(rows) => Ok(object_info::group_trigger_rows(&rows)),
        Err(CoreError::Query(err) | CoreError::Auth(err)) => {
            tracing::debug!("failed to load triggers for {name}: {err}");
            Ok(Vec::new())
        }
        Err(err) => Err(err),
    }
}

/// Loads one routine definition from SQL Server and classifies hidden definitions.
async fn get_routine_definition_on_client(
    client: &mut MssqlClient,
    routine: &RoutineRef,
) -> CoreResult<String> {
    let schema = routine.schema.clone().unwrap_or_else(|| "dbo".to_string());
    let params: [&dyn ToSql; 2] = [&schema, &routine.name];
    let rows = inspect_query_on_client(client, metadata::ROUTINE_DEFINITION, &params).await?;
    let Some(row) = rows.first() else {
        return Err(CoreError::Query(format!(
            "Routine not found: {} (refresh the explorer)",
            object_info::routine_display(routine)
        )));
    };
    let definition: Option<&str> = row
        .try_get("definition")
        .map_err(conn::map_tiberius_error)?;
    let object_type: Option<&str> = row
        .try_get("object_type")
        .map_err(conn::map_tiberius_error)?;
    let is_encrypted: Option<i32> = row
        .try_get("is_encrypted")
        .map_err(conn::map_tiberius_error)?;
    match definition {
        Some(sql) => Ok(sql.to_string()),
        None => Err(object_info::missing_routine_definition_error(
            routine,
            object_type.unwrap_or(""),
            is_encrypted,
        )),
    }
}

/// Runs a diagram table-list query and assembles the resulting diagram on one client.
async fn load_diagram_tables_on_client(
    client: &mut MssqlClient,
    sql: &str,
    params: &[&dyn ToSql],
) -> CoreResult<DiagramSchema> {
    let rows = inspect_query_on_client(client, sql, params).await?;
    let table_rows = rows
        .iter()
        .map(diagram::map_table_row)
        .collect::<CoreResult<Vec<_>>>()?;
    build_diagram_on_client(client, table_rows).await
}

/// Fetches columns and relations for selected tables and assembles them into a diagram.
async fn build_diagram_on_client(
    client: &mut MssqlClient,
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

    let ids: Vec<i32> = table_rows.iter().map(|row| row.object_id).collect();
    let placeholders = (1..=ids.len())
        .map(|index| format!("@P{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let params: Vec<&dyn ToSql> = ids.iter().map(|id| id as &dyn ToSql).collect();

    let columns_sql = metadata::diagram_columns_sql(&placeholders);
    let column_rows = inspect_query_on_client(client, &columns_sql, &params)
        .await?
        .iter()
        .map(diagram::map_column_row)
        .collect::<CoreResult<Vec<_>>>()?;

    let foreign_keys_sql = metadata::diagram_foreign_keys_sql(&placeholders);
    let relation_parts = inspect_query_on_client(client, &foreign_keys_sql, &params)
        .await?
        .iter()
        .map(diagram::map_relation_part)
        .collect::<CoreResult<Vec<_>>>()?;

    let mut schema = diagram::assemble_diagram(table_rows, column_rows, relation_parts);
    schema.truncated = truncated;
    Ok(schema)
}

/// Implements `load_diagram` against one selected client.
async fn load_diagram_on_client(
    client: &mut MssqlClient,
    scope: &DiagramScope,
) -> CoreResult<DiagramSchema> {
    match scope {
        DiagramScope::Database => {
            load_diagram_tables_on_client(client, metadata::DIAGRAM_TABLES_DATABASE, &[]).await
        }
        DiagramScope::Schema(schema) => {
            let params: [&dyn ToSql; 1] = [schema];
            load_diagram_tables_on_client(client, metadata::DIAGRAM_TABLES_SCHEMA, &params).await
        }
        DiagramScope::Table(table_id) => {
            let quoted = if table_id.schema.is_empty() {
                quote_tsql_ident(&table_id.name)
            } else {
                format!(
                    "{}.{}",
                    quote_tsql_ident(&table_id.schema),
                    quote_tsql_ident(&table_id.name)
                )
            };
            let rows =
                inspect_query_on_client(client, metadata::DIAGRAM_TABLES_FOCUS, &[&quoted]).await?;
            let table_rows = rows
                .iter()
                .map(diagram::map_table_row)
                .collect::<CoreResult<Vec<_>>>()?;
            if table_rows.is_empty() {
                return Err(CoreError::Query(format!("Object not found: {table_id}")));
            }
            build_diagram_on_client(client, table_rows).await
        }
        DiagramScope::Tables(ids) => {
            let mut ids = ids.clone();
            ids.sort();
            ids.dedup();
            if ids.is_empty() {
                return Err(CoreError::Query(
                    "None of the selected tables were found".into(),
                ));
            }
            let mut storage: Vec<&str> = Vec::new();
            let mut count = 0usize;
            for id in ids.iter().take(MAX_DIAGRAM_TABLES + 1) {
                storage.push(id.schema.as_str());
                storage.push(id.name.as_str());
                count += 1;
            }
            let sql = metadata::diagram_tables_selected_sql(count);
            let params: Vec<&dyn ToSql> = storage.iter().map(|value| value as &dyn ToSql).collect();
            let rows = inspect_query_on_client(client, &sql, &params).await?;
            let table_rows = rows
                .iter()
                .map(diagram::map_table_row)
                .collect::<CoreResult<Vec<_>>>()?;
            if table_rows.is_empty() {
                return Err(CoreError::Query(
                    "None of the selected tables were found".into(),
                ));
            }
            build_diagram_on_client(client, table_rows).await
        }
    }
}

/// Drives every batch and keeps the first result set that actually has columns.
async fn run_pipeline(
    mut client: MssqlClient,
    batches: Vec<String>,
    read_only: bool,
    max_rows: usize,
) -> (MssqlClient, CoreResult<TabularResult>) {
    let mut first_result = None;

    for batch in batches {
        match run_batch(&mut client, &batch, read_only, max_rows).await {
            Ok(Some(result)) => {
                if first_result.is_none() {
                    first_result = Some(result);
                }
            }
            Ok(None) => {}
            Err(err) => {
                if read_only {
                    rollback_read_only(&mut client).await;
                }
                return (client, Err(err));
            }
        }
    }

    (client, Ok(first_result.unwrap_or_default()))
}

/// Whether a batch may be capped with `SET ROWCOUNT`.
///
/// `SET ROWCOUNT` silently truncates `INSERT`, `UPDATE` and `DELETE` as well as `SELECT`, so it
/// must only be applied to read-only work. Read-only sessions are already validated by the SQL
/// guard; writable sessions still need the per-batch read-only check.
fn should_apply_rowcount(batch: &str, read_only: bool) -> bool {
    read_only || sql_guard::is_read_only_dialect(batch, sql_guard::Dialect::TSql)
}

/// Executes one T-SQL batch and collects its first result set.
async fn run_batch(
    client: &mut MssqlClient,
    batch: &str,
    read_only: bool,
    max_rows: usize,
) -> CoreResult<Option<TabularResult>> {
    let script = if read_only {
        // Layer 2: even a statement that slips past the string guard cannot commit. The batch
        // ends with a rollback so a normal return never leaves the transaction open, and resets
        // `XACT_ABORT` so later non-read-only queries on the same connection keep its default.
        // The error path below rolls back and resets explicitly because `XACT_ABORT ON` aborts
        // the rest of the batch.
        format!(
            "SET XACT_ABORT ON;\nBEGIN TRAN;\n{batch}\nIF @@TRANCOUNT > 0 ROLLBACK TRAN;\nSET XACT_ABORT OFF;"
        )
    } else {
        batch.to_string()
    };

    let apply_rowcount = max_rows > 0 && should_apply_rowcount(batch, read_only);
    if apply_rowcount {
        let server_cap = max_rows.saturating_add(1).min(MAX_ROWS_LIMIT + 1);
        let set = format!("SET ROWCOUNT {server_cap}");
        if let Err(err) = drain_control_query(client, set).await {
            return Err(conn::map_tiberius_error(err));
        }
    }

    let outcome = match client.simple_query(script).await {
        Ok(stream) => collect_first_result_set(stream, max_rows).await,
        Err(err) => Err(conn::map_tiberius_error(err)),
    };

    if apply_rowcount {
        // Always clear the session setting, even when the batch failed. A failed reset means the
        // session state is unknown, so surface a connection error to force a reconnect instead of
        // returning a dirty client to the pool.
        if let Err(err) = drain_control_query(client, "SET ROWCOUNT 0".to_string()).await {
            return Err(CoreError::Connection(format!(
                "failed to reset SET ROWCOUNT: {err}"
            )));
        }
    }

    outcome
}

/// Runs a small session-control batch and drains its response completely.
async fn drain_control_query(
    client: &mut MssqlClient,
    sql: String,
) -> Result<(), tiberius::error::Error> {
    let stream = client.simple_query(sql).await?;
    stream.into_results().await?;
    Ok(())
}

/// Best-effort rollback used when a read-only batch fails.
///
/// A failed batch never reaches the trailing `SET XACT_ABORT OFF` of the wrapper script, so the
/// reset has to happen here as well; otherwise the connection keeps `XACT_ABORT ON` for later
/// non-read-only queries.
async fn rollback_read_only(client: &mut MssqlClient) {
    match client
        .simple_query("IF @@TRANCOUNT > 0 ROLLBACK TRAN;\nSET XACT_ABORT OFF")
        .await
    {
        Ok(stream) => {
            if let Err(err) = stream.into_results().await {
                tracing::debug!("failed to drain the MSSQL rollback response: {err}");
            }
        }
        Err(err) => tracing::debug!("failed to roll back the read-only MSSQL transaction: {err}"),
    }
}

/// Collects the first result set with columns, draining the rest of the stream so the connection
/// stays usable.
async fn collect_first_result_set(
    mut stream: QueryStream<'_>,
    max_rows: usize,
) -> CoreResult<Option<TabularResult>> {
    let mut columns: Option<Vec<ColumnMeta>> = None;
    let mut first_result_index: Option<usize> = None;
    let mut rows = Vec::new();
    let mut truncated = false;

    while let Some(item) = stream.try_next().await.map_err(conn::map_tiberius_error)? {
        match item {
            QueryItem::Metadata(meta) => {
                if columns.is_none() && !meta.columns().is_empty() {
                    first_result_index = Some(meta.result_index());
                    columns = Some(column_meta(meta.columns()));
                }
            }
            QueryItem::Row(row) => {
                if columns.is_none() && !row.columns().is_empty() {
                    first_result_index = Some(row.result_index());
                    columns = Some(column_meta(row.columns()));
                }
                if first_result_index != Some(row.result_index()) {
                    continue;
                }

                if rows.len() < max_rows {
                    rows.push(decode_row(row));
                } else {
                    truncated = true;
                }
            }
        }
    }

    Ok(columns.map(|columns| TabularResult {
        columns,
        rows,
        rows_affected: None,
        truncated,
        editability: Editability::Unknown,
    }))
}

fn column_meta(columns: &[tiberius::Column]) -> Vec<ColumnMeta> {
    columns
        .iter()
        .map(|column| ColumnMeta {
            name: column.name().to_string(),
            type_name: Some(column_type_name(column.column_type()).to_string()),
            nullable: None,
        })
        .collect()
}

fn decode_row(row: Row) -> Vec<CellValue> {
    row.into_iter().map(decode).collect()
}

async fn wait_for_cancel(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Role of one session batch in an execution-plan request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExplainBatchRole {
    Setup,
    Statement,
    Teardown,
}

/// One simple-query batch sent on the dedicated explain connection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExplainBatch {
    role: ExplainBatchRole,
    sql: String,
}

/// Builds the exact simple-query batch sequence for `mode`.
fn explain_batches(sql: &str, mode: ExplainMode) -> Vec<ExplainBatch> {
    let setup = |batch: &str| ExplainBatch {
        role: ExplainBatchRole::Setup,
        sql: batch.to_string(),
    };
    match mode {
        ExplainMode::Estimated => vec![
            setup(ESTIMATED_EXPLAIN_SETUP_BATCH),
            ExplainBatch {
                role: ExplainBatchRole::Statement,
                sql: sql.to_string(),
            },
        ],
        ExplainMode::Actual => vec![
            setup(ACTUAL_EXPLAIN_SETUP_BATCH),
            setup(ACTUAL_EXPLAIN_STATISTICS_BATCH),
            ExplainBatch {
                role: ExplainBatchRole::Statement,
                // A bare procedure call must be the first statement in its batch, so keeping a
                // harmless SET in front makes that syntax invalid at the server parser level too.
                sql: format!("SET NOCOUNT ON;\n{sql}"),
            },
            ExplainBatch {
                role: ExplainBatchRole::Teardown,
                sql: ACTUAL_EXPLAIN_ROLLBACK_BATCH.to_string(),
            },
        ],
    }
}

/// Whether a result-set metadata block is SQL Server's Showplan XML result set.
fn is_showplan_metadata(columns: &[tiberius::Column]) -> bool {
    columns.len() == 1 && columns[0].name() == SHOWPLAN_COLUMN_NAME
}

/// Formats the user-facing message for SQL Server's SHOWPLAN permission error.
fn explain_error_for_code(code: u32, message: &str) -> Option<String> {
    (code == SHOWPLAN_DENIED_ERROR).then(|| {
        format!(
            "SQL Server denied access to the execution plan: SHOWPLAN permission is required \
             ({message})"
        )
    })
}

fn map_explain_error(err: tiberius::error::Error) -> CoreError {
    if let tiberius::error::Error::Server(token) = &err
        && let Some(message) = explain_error_for_code(token.code(), token.message())
    {
        return CoreError::Query(message);
    }
    conn::map_tiberius_error(err)
}

#[derive(Debug, Default)]
struct CollectedPlans {
    docs: Vec<String>,
    truncated: bool,
}

/// Runs the explain batch sequence for `request` on the dedicated client.
async fn run_explain(
    client: &mut MssqlClient,
    request: &ExplainRequest,
) -> CoreResult<CollectedPlans> {
    let batches = explain_batches(&request.sql, request.mode);
    let mut collected: Option<CollectedPlans> = None;
    let outcome = async {
        for batch in &batches {
            match batch.role {
                ExplainBatchRole::Setup => {
                    drain_explain_batch(client, &batch.sql).await?;
                }
                ExplainBatchRole::Statement => {
                    let stream = client
                        .simple_query(&batch.sql)
                        .await
                        .map_err(map_explain_error)?;
                    collected = Some(collect_showplan_documents(stream).await?);
                }
                ExplainBatchRole::Teardown => {
                    // Executed below once the statement outcome is known, so rollback still
                    // happens when the statement batch fails.
                }
            }
        }
        Ok::<(), CoreError>(())
    }
    .await;

    if request.mode == ExplainMode::Actual {
        best_effort_explain_rollback(client).await;
    }

    outcome?;
    collected
        .ok_or_else(|| CoreError::Internal("EXPLAIN batch sequence had no statement".to_string()))
}

/// Runs a small session-control batch and drains its response completely.
async fn drain_explain_batch(client: &mut MssqlClient, sql: &str) -> CoreResult<()> {
    let stream = client.simple_query(sql).await.map_err(map_explain_error)?;
    stream.into_results().await.map_err(map_explain_error)?;
    Ok(())
}

/// Best-effort rollback for an actual execution-plan transaction.
async fn best_effort_explain_rollback(client: &mut MssqlClient) {
    match client.simple_query(ACTUAL_EXPLAIN_ROLLBACK_BATCH).await {
        Ok(stream) => {
            if let Err(err) = stream.into_results().await {
                tracing::debug!("failed to drain the MSSQL EXPLAIN rollback response: {err}");
            }
        }
        Err(err) => tracing::debug!("failed to roll back the MSSQL EXPLAIN transaction: {err}"),
    }
}

/// Collects Showplan XML documents from a statement's response stream.
///
/// Normal result rows are discarded as soon as they are seen instead of being buffered.
async fn collect_showplan_documents(mut stream: QueryStream<'_>) -> CoreResult<CollectedPlans> {
    let mut current_is_plan_set = false;
    let mut collected = CollectedPlans::default();
    let mut total_bytes = 0usize;

    while let Some(item) = stream.try_next().await.map_err(map_explain_error)? {
        match item {
            QueryItem::Metadata(metadata) => {
                current_is_plan_set = is_showplan_metadata(metadata.columns());
            }
            QueryItem::Row(row) => {
                if !current_is_plan_set {
                    // Discard normal result rows immediately without buffering them.
                    continue;
                }
                let Some(data) = row.into_iter().next() else {
                    continue;
                };
                let CellValue::Text(text) = decode(data) else {
                    continue;
                };
                let trimmed = text.trim();
                if !trimmed.contains("<ShowPlanXML") {
                    continue;
                }
                if collected.truncated {
                    continue;
                }
                let next_bytes = total_bytes.saturating_add(trimmed.len());
                if collected.docs.len() >= EXPLAIN_MAX_DOCUMENTS || next_bytes > EXPLAIN_MAX_BYTES {
                    collected.truncated = true;
                    continue;
                }
                total_bytes = next_bytes;
                collected.docs.push(trimmed.to_string());
            }
        }
    }

    Ok(collected)
}

/// Creates [`MssqlProvider`] instances for MSSQL profiles.
pub struct MssqlProviderFactory;

#[async_trait]
impl ProviderFactory for MssqlProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Mssql
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::Mssql
            && matches!(
                profile.auth,
                kestrel_core::AuthMethod::Credentials { .. }
                    | kestrel_core::AuthMethod::WindowsAuth
            )
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let has_explicit_database = profile
            .database
            .as_deref()
            .map(str::trim)
            .is_some_and(|database| !database.is_empty());
        let config = build_config(profile, secrets.as_ref())?;
        let provider = MssqlProvider::open(config, profile.id, profile.read_only)
            .await
            .map_err(|err| annotate_default_database_error(err, has_explicit_database))?;
        Ok(Arc::new(provider))
    }
}

fn annotate_default_database_error(err: CoreError, has_explicit_database: bool) -> CoreError {
    if has_explicit_database {
        return err;
    }
    let is_db_access_error = match &err {
        CoreError::Auth(message) | CoreError::Query(message) => {
            message.contains("Cannot open database")
                || message.contains("not able to access the database")
        }
        _ => false,
    };
    if !is_db_access_error {
        return err;
    }
    match err {
        CoreError::Auth(message) => CoreError::Auth(format!(
            "{message} Specify a database name your account has access to in the Database field."
        )),
        CoreError::Query(message) => CoreError::Auth(format!(
            "{message} Specify a database name your account has access to in the Database field."
        )),
        other => other,
    }
}

struct DmvColumn {
    source_database: Option<String>,
    source_schema: Option<String>,
    source_table: Option<String>,
    source_column: Option<String>,
    system_type_name: Option<String>,
    nullable: bool,
    computed: bool,
    identity: bool,
}

struct ResolvedMssqlColumn {
    base_name: String,
    sql_type: String,
    nullable: bool,
    class: ValueClass,
    editable: Result<(), String>,
    comparable: bool,
    pk_allowed: bool,
}

fn get_opt_string(row: &Row, name: &str) -> Result<Option<String>, String> {
    let value: Option<&str> = row.try_get(name).map_err(|err| err.to_string())?;
    Ok(value.map(str::to_string))
}

fn get_opt_i32(row: &Row, name: &str) -> Result<Option<i32>, String> {
    row.try_get(name).map_err(|err| err.to_string())
}

fn get_opt_bool(row: &Row, name: &str) -> Result<Option<bool>, String> {
    row.try_get(name).map_err(|err| err.to_string())
}

async fn mssql_catalog_rows(
    client: &mut MssqlClient,
    sql: &'static str,
    params: &[&dyn ToSql],
    healthy: &mut bool,
) -> Result<Vec<Row>, String> {
    let local_params: Vec<&dyn ToSql> = params.to_vec();
    let outcome = tokio::time::timeout(META_TIMEOUT, async {
        let stream = client
            .query(sql, &local_params)
            .await
            .map_err(conn::map_tiberius_error)?;
        stream
            .into_first_result()
            .await
            .map_err(conn::map_tiberius_error)
    })
    .await;

    match outcome {
        Err(_) => {
            *healthy = false;
            Err("edit metadata lookup timed out".to_string())
        }
        Ok(Err(err)) => {
            if !matches!(
                &err,
                CoreError::Query(_) | CoreError::Auth(_) | CoreError::ReadOnlyViolation(_)
            ) {
                *healthy = false;
            }
            Err(err.to_string())
        }
        Ok(Ok(rows)) => Ok(rows),
    }
}

fn parsed_object_name(parsed: &ParsedTable) -> String {
    let mut parts = Vec::new();
    if let Some(database) = &parsed.database {
        parts.push(quote_tsql_ident(database));
    }
    if let Some(schema) = &parsed.schema {
        parts.push(quote_tsql_ident(schema));
    }
    parts.push(quote_tsql_ident(&parsed.table));
    parts.join(".")
}

fn type_base_name(sql_type: &str) -> String {
    sql_type
        .trim()
        .split(['(', ' '])
        .next()
        .unwrap_or("")
        .trim_matches(['[', ']'])
        .to_ascii_lowercase()
}

fn classify_mssql_type(base: &str) -> ValueClass {
    match base {
        "tinyint" | "smallint" | "int" | "bigint" => ValueClass::Integer,
        "decimal" | "numeric" => ValueClass::Decimal,
        "float" | "real" => ValueClass::Float,
        "bit" => ValueClass::Bool,
        "uniqueidentifier" => ValueClass::Uuid,
        "date" | "time" | "datetime" | "smalldatetime" | "datetime2" | "datetimeoffset" => {
            ValueClass::Temporal
        }
        "char" | "varchar" | "nchar" | "nvarchar" | "text" | "ntext" => ValueClass::Text,
        _ => ValueClass::Other,
    }
}

fn mssql_pk_allowed(base: &str) -> bool {
    matches!(
        base,
        "tinyint"
            | "smallint"
            | "int"
            | "bigint"
            | "decimal"
            | "numeric"
            | "bit"
            | "uniqueidentifier"
            | "char"
            | "varchar"
            | "nchar"
            | "nvarchar"
            | "date"
            | "time"
            | "datetime"
            | "smalldatetime"
            | "datetime2"
            | "datetimeoffset"
    )
}

async fn resolve_editability(
    client: &mut MssqlClient,
    sql: &str,
    column_count: usize,
) -> (Editability, bool) {
    let mut healthy = true;
    let outcome = resolve_editability_inner(client, sql, column_count, &mut healthy).await;
    let editability = match outcome {
        Ok(target) => Editability::Editable(Arc::new(target)),
        Err(reason) => Editability::Unavailable(reason),
    };
    (editability, healthy)
}

async fn resolve_editability_inner(
    client: &mut MssqlClient,
    sql: &str,
    column_count: usize,
    healthy: &mut bool,
) -> Result<EditTarget, String> {
    let parsed = single_table_select(sql, Dialect::TSql)?;

    let sql_param = sql.to_string();
    let dmv_params: [&dyn ToSql; 1] = [&sql_param];
    let dmv_rows =
        mssql_catalog_rows(client, metadata::EDIT_RESULT_COLUMNS, &dmv_params, healthy).await?;
    if dmv_rows.len() != column_count {
        return Err("column metadata does not match the result set".to_string());
    }

    let mut columns = Vec::with_capacity(dmv_rows.len());
    for row in &dmv_rows {
        let ordinal = get_opt_i32(row, "column_ordinal")?
            .ok_or_else(|| "column ordinal is NULL".to_string())?;
        if ordinal <= 0 {
            return Err("column ordinal is invalid".to_string());
        }
        columns.push(DmvColumn {
            source_database: get_opt_string(row, "source_database")?,
            source_schema: get_opt_string(row, "source_schema")?,
            source_table: get_opt_string(row, "source_table")?,
            source_column: get_opt_string(row, "source_column")?,
            system_type_name: get_opt_string(row, "system_type_name")?,
            nullable: get_opt_bool(row, "is_nullable")?.unwrap_or(false),
            computed: get_opt_bool(row, "is_computed_column")?.unwrap_or(false),
            identity: get_opt_bool(row, "is_identity_column")?.unwrap_or(false),
        });
    }

    let mut table: Option<(String, String)> = None;
    for column in &columns {
        if let Some(source_table) = &column.source_table {
            if column.source_database.is_none() {
                return Err("column source database is missing".to_string());
            }
            let source_schema = column
                .source_schema
                .clone()
                .ok_or_else(|| "column source schema is missing".to_string())?;
            match &table {
                None => table = Some((source_schema, source_table.clone())),
                Some((schema_name, table_name))
                    if schema_name.eq_ignore_ascii_case(&source_schema)
                        && table_name.eq_ignore_ascii_case(source_table) => {}
                Some(_) => {
                    return Err("query selects columns from more than one table".to_string());
                }
            }
        }
    }
    let Some((source_schema, source_table)) = table else {
        return Err("query does not select columns from a table".to_string());
    };

    let parsed_name = parsed_object_name(&parsed);
    let object_params: [&dyn ToSql; 3] = [&parsed_name, &source_schema, &source_table];
    let object_rows =
        mssql_catalog_rows(client, metadata::EDIT_TABLE_OBJECT, &object_params, healthy).await?;
    let object_row = object_rows
        .first()
        .ok_or_else(|| "table verification returned no rows".to_string())?;
    let database_name = get_opt_string(object_row, "database_name")?
        .ok_or_else(|| "DB_NAME() returned NULL".to_string())?;
    let parsed_object_id = get_opt_i32(object_row, "parsed_object_id")?;
    let source_object_id = get_opt_i32(object_row, "source_object_id")?;
    let source_type = get_opt_string(object_row, "source_type")?;
    if source_object_id.is_none()
        || parsed_object_id.is_none()
        || parsed_object_id != source_object_id
    {
        return Err("query does not resolve to the described table".to_string());
    }
    if source_type.as_deref().map(str::trim) != Some("U") {
        return Err("only user tables are editable".to_string());
    }
    if let Some(parsed_database) = &parsed.database
        && !parsed_database.eq_ignore_ascii_case(&database_name)
    {
        return Err("cross-database edits are not supported".to_string());
    }
    for column in &columns {
        if let Some(source_database) = &column.source_database
            && !source_database.eq_ignore_ascii_case(&database_name)
        {
            return Err("cross-database edits are not supported".to_string());
        }
    }

    let pk_params: [&dyn ToSql; 2] = [&source_schema, &source_table];
    let pk_rows =
        mssql_catalog_rows(client, metadata::EDIT_PRIMARY_KEY, &pk_params, healthy).await?;
    let mut pk_names = Vec::with_capacity(pk_rows.len());
    for row in &pk_rows {
        let name = get_opt_string(row, "column_name")?
            .ok_or_else(|| "primary key column name is NULL".to_string())?;
        pk_names.push(name);
    }
    if pk_names.is_empty() {
        return Err("table has no primary key".to_string());
    }

    let type_rows =
        mssql_catalog_rows(client, metadata::EDIT_TABLE_COLUMNS, &pk_params, healthy).await?;
    let mut catalog: HashMap<String, (String, bool)> = HashMap::new();
    for row in &type_rows {
        let name =
            get_opt_string(row, "column_name")?.ok_or_else(|| "column name is NULL".to_string())?;
        let type_name = get_opt_string(row, "type_name")?.unwrap_or_default();
        let is_udt = get_opt_bool(row, "is_user_defined")?.unwrap_or(false);
        catalog.insert(name.to_ascii_lowercase(), (type_name, is_udt));
    }

    let mut occurrences: HashMap<String, usize> = HashMap::new();
    for column in &columns {
        if column.source_table.is_some()
            && let Some(source_column) = &column.source_column
        {
            *occurrences
                .entry(source_column.to_ascii_lowercase())
                .or_default() += 1;
        }
    }
    let pk_set: HashSet<String> = pk_names
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    let mut resolved = Vec::with_capacity(columns.len());
    for column in &columns {
        if column.source_table.is_none() {
            resolved.push(None);
            continue;
        }
        let source_column = column
            .source_column
            .clone()
            .ok_or_else(|| "column source name is missing".to_string())?;
        let lower = source_column.to_ascii_lowercase();
        let Some(sql_type) = column
            .system_type_name
            .clone()
            .filter(|type_name| !type_name.trim().is_empty())
        else {
            return Err(format!(
                "column '{source_column}' type metadata is unavailable"
            ));
        };
        let (catalog_type_name, is_udt) = catalog.get(&lower).cloned().ok_or_else(|| {
            format!("column '{source_column}' was not found in the table catalog")
        })?;
        let base = type_base_name(&sql_type);
        let catalog_base = type_base_name(&catalog_type_name);
        let is_udt = is_udt || catalog_type_name.contains('.');
        let class = classify_mssql_type(&base);
        let is_pk = pk_set.contains(&lower);
        let duplicate = occurrences.get(&lower).copied().unwrap_or(0) > 1;
        let rowversion = matches!(base.as_str(), "timestamp" | "rowversion")
            || matches!(catalog_base.as_str(), "timestamp" | "rowversion");
        let binary = matches!(base.as_str(), "binary" | "varbinary" | "image")
            || matches!(catalog_base.as_str(), "binary" | "varbinary" | "image");
        let sql_variant = base == "sql_variant" || catalog_base == "sql_variant";
        let editable = if is_pk {
            Err("primary key columns cannot be edited".to_string())
        } else if column.computed {
            Err("computed columns cannot be edited".to_string())
        } else if column.identity {
            Err("identity columns cannot be edited".to_string())
        } else if duplicate {
            Err("column appears more than once in the result set".to_string())
        } else if is_udt {
            Err("user-defined types are not editable".to_string())
        } else if rowversion {
            Err("rowversion columns cannot be edited".to_string())
        } else if binary {
            Err("binary columns cannot be edited".to_string())
        } else if sql_variant {
            Err("sql_variant columns cannot be edited".to_string())
        } else {
            Ok(())
        };
        let comparable = !matches!(
            base.as_str(),
            "float"
                | "real"
                | "datetime"
                | "smalldatetime"
                | "text"
                | "ntext"
                | "xml"
                | "money"
                | "smallmoney"
        ) && !matches!(
            catalog_base.as_str(),
            "float"
                | "real"
                | "datetime"
                | "smalldatetime"
                | "text"
                | "ntext"
                | "xml"
                | "money"
                | "smallmoney"
        );
        let pk_allowed = mssql_pk_allowed(&base) && !is_udt;
        resolved.push(Some(ResolvedMssqlColumn {
            base_name: source_column,
            sql_type,
            nullable: column.nullable,
            class,
            editable,
            comparable,
            pk_allowed,
        }));
    }

    let mut key = Vec::with_capacity(pk_names.len());
    for pk_name in &pk_names {
        let index = columns
            .iter()
            .position(|column| {
                column.source_table.is_some()
                    && column
                        .source_column
                        .as_deref()
                        .is_some_and(|name| name.eq_ignore_ascii_case(pk_name))
            })
            .ok_or_else(|| {
                format!("primary key column '{pk_name}' is not included in the result set")
            })?;
        let info = resolved[index]
            .as_ref()
            .ok_or_else(|| format!("primary key column '{pk_name}' is not a base column"))?;
        if !info.pk_allowed {
            return Err(format!(
                "primary key column '{}' has an unsupported type '{}'",
                info.base_name, info.sql_type
            ));
        }
        key.push(index);
    }

    let edit_columns = resolved
        .into_iter()
        .map(|column| {
            column.map(|column| EditColumn {
                name: column.base_name,
                sql_type: column.sql_type,
                class: column.class,
                nullable: column.nullable,
                editable: column.editable,
                comparable: column.comparable,
            })
        })
        .collect();

    Ok(EditTarget {
        dialect: Dialect::TSql,
        database: Some(database_name),
        schema: source_schema,
        table: source_table,
        columns: edit_columns,
        key,
    })
}

fn cell_to_param_string(cell: &CellValue) -> CoreResult<Option<String>> {
    match cell {
        CellValue::Null => Ok(None),
        CellValue::Text(value) | CellValue::Other(value) => Ok(Some(value.to_string())),
        CellValue::Bool(value) => Ok(Some(if *value {
            "true".to_string()
        } else {
            "false".to_string()
        })),
        CellValue::Int(value) => Ok(Some(value.to_string())),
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
            Ok(Some(text))
        }
        CellValue::Bytes(_) => Err(CoreError::Query(
            "binary values are not supported as edit parameters".to_string(),
        )),
    }
}

fn qualified_mssql_table(target: &EditTarget) -> String {
    match &target.database {
        Some(database) if !database.is_empty() => format!(
            "{}.{}.{}",
            quote_tsql_ident(database),
            quote_tsql_ident(&target.schema),
            quote_tsql_ident(&target.table)
        ),
        _ => format!(
            "{}.{}",
            quote_tsql_ident(&target.schema),
            quote_tsql_ident(&target.table)
        ),
    }
}

fn build_readback_sql(target: &EditTarget, row: &RowEdit) -> CoreResult<String> {
    let mut columns = Vec::with_capacity(row.cells.len());
    for cell in &row.cells {
        let column = target
            .columns
            .get(cell.col)
            .and_then(Option::as_ref)
            .ok_or_else(|| CoreError::Internal("validated edit column is missing".to_string()))?;
        columns.push(quote_tsql_ident(&column.name));
    }
    if columns.is_empty() {
        return Err(CoreError::Internal("row has no edited columns".to_string()));
    }

    let mut predicates = Vec::with_capacity(target.key.len());
    let mut param_index = 0usize;
    for &key_index in &target.key {
        let column = target
            .columns
            .get(key_index)
            .and_then(Option::as_ref)
            .ok_or_else(|| CoreError::Internal("validated key column is missing".to_string()))?;
        param_index += 1;
        let placeholder = format!("@P{param_index}");
        let value = if column.class == ValueClass::Text {
            placeholder
        } else {
            mssql_convert_expression(&column.sql_type, &placeholder)
        };
        predicates.push(format!("{} = {}", quote_tsql_ident(&column.name), value));
    }
    if predicates.is_empty() {
        return Err(CoreError::Internal("edit target has no key".to_string()));
    }

    Ok(format!(
        "SELECT {} FROM {} WHERE {}",
        columns.join(", "),
        qualified_mssql_table(target),
        predicates.join(" AND ")
    ))
}

async fn best_effort_rollback(client: &mut MssqlClient) {
    match client
        .simple_query("IF @@TRANCOUNT > 0 ROLLBACK TRAN;")
        .await
    {
        Ok(stream) => {
            if let Err(err) = stream.into_results().await {
                tracing::debug!("failed to drain the MSSQL rollback response: {err}");
            }
        }
        Err(err) => tracing::debug!("failed to roll back the MSSQL edit transaction: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use kestrel_core::{
        AdminObjectKind, AuthMethod, Environment, InMemorySecretStore, SecretKey, TabularResult,
    };

    use super::*;

    fn credentials() -> AuthMethod {
        AuthMethod::Credentials {
            username: "sa".to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        }
    }

    fn profile(auth: AuthMethod, read_only: bool) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "primary",
            ServiceKind::Mssql,
            Environment::Dev,
            "sql.internal",
            auth,
        );
        profile.read_only = read_only;
        profile
    }

    fn offline(read_only: bool) -> MssqlProvider {
        let profile = profile(credentials(), read_only);
        let config = build_config(&profile, &InMemorySecretStore::new()).expect("config");
        MssqlProvider::from_parts(profile.id, read_only, config, None)
    }

    #[test]
    fn factory_kind_and_support() {
        let factory = MssqlProviderFactory;
        assert_eq!(factory.kind(), ServiceKind::Mssql);

        assert!(factory.supports(&profile(credentials(), false)));
        assert!(factory.supports(&profile(AuthMethod::WindowsAuth, false)));

        let mut postgres = profile(credentials(), false);
        postgres.kind = ServiceKind::Postgres;
        assert!(!factory.supports(&postgres));
    }

    #[test]
    fn connection_metadata_is_exposed_without_connecting() {
        let provider = offline(true);
        assert_eq!(provider.kind(), ServiceKind::Mssql);
        assert!(provider.read_only());
        assert_ne!(provider.id(), Uuid::nil());
    }

    #[test]
    fn three_part_object_names_must_target_the_current_database() {
        let parts = parse_object_name("[Sales].[dbo].[orders]", Dialect::TSql).expect("parses");
        assert!(validate_object_database(&parts, Some("Sales"), "[Sales].[dbo].[orders]").is_ok());
        assert!(validate_object_database(&parts, Some("sales"), "[Sales].[dbo].[orders]").is_ok());
        let err = validate_object_database(&parts, Some("Other"), "[Sales].[dbo].[orders]")
            .expect_err("cross-database inspection must be rejected");
        assert!(matches!(err, CoreError::Query(_)), "{err:?}");
        assert!(
            err.to_string().contains("Cross-database"),
            "unexpected error: {err}"
        );

        let local = parse_object_name("[dbo].[orders]", Dialect::TSql).expect("parses");
        assert!(validate_object_database(&local, None, "[dbo].[orders]").is_ok());
    }

    #[test]
    fn preview_sql_uses_top_and_escapes_brackets() {
        let provider = offline(false);
        let table = TableRef {
            schema: Some("dbo".to_string()),
            name: "we]ird".to_string(),
            kind: "table".to_string(),

            row_estimate: None,
        };
        assert_eq!(
            provider.preview_sql(&table, 25),
            "SELECT TOP (25) * FROM [dbo].[we]]ird]"
        );
    }

    #[tokio::test]
    async fn read_only_violations_are_rejected_before_connecting() {
        let provider = offline(true);
        let err = provider
            .execute(QueryRequest::new("DELETE FROM [dbo].[users]"))
            .await
            .expect_err("writes must be blocked");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
    }

    #[tokio::test]
    async fn empty_scripts_return_an_empty_result_without_connecting() {
        let provider = offline(false);
        let result = provider
            .execute(QueryRequest::new("   \nGO\n  "))
            .await
            .expect("empty script");
        assert_eq!(result, TabularResult::empty());
    }

    #[tokio::test]
    async fn parameters_are_rejected_before_connecting() {
        let provider = offline(false);
        let err = provider
            .execute(QueryRequest::new("SELECT @P1").with_params(vec![CellValue::Int(1)]))
            .await
            .expect_err("parameters are unsupported");
        assert!(matches!(err, CoreError::Unsupported(_)));
    }

    #[tokio::test]
    async fn pre_cancelled_requests_do_not_connect() {
        let provider = offline(false);
        let token = CancellationToken::new();
        token.cancel();
        let err = provider
            .execute(QueryRequest::new("SELECT 1").with_cancel(token))
            .await
            .expect_err("cancelled before start");
        assert!(matches!(err, CoreError::Cancelled));
    }

    #[tokio::test]
    async fn disconnected_providers_fail_cleanly() {
        let provider = offline(false);
        provider.disconnect().await.expect("disconnect");
        assert!(matches!(
            provider.test_connection().await,
            Err(CoreError::Connection(_))
        ));
        assert!(matches!(
            provider.execute(QueryRequest::new("SELECT 1")).await,
            Err(CoreError::Connection(_))
        ));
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
            "each session must own its execution client slot"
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
        let session = provider.clone().open_session().expect("mssql sessions");
        let err = session
            .execute(QueryRequest::new("DELETE FROM [dbo].[users]"))
            .await
            .expect_err("read-only sessions must reject writes");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)), "{err:?}");
    }

    #[tokio::test]
    async fn disconnect_closes_existing_sessions_and_blocks_new_ones() {
        let provider = Arc::new(offline(false));
        let existing = provider.clone().open_session().expect("mssql sessions");
        provider.disconnect().await.expect("disconnect");

        assert!(matches!(
            existing.execute(QueryRequest::new("SELECT 1")).await,
            Err(CoreError::Connection(_))
        ));
        let late = provider
            .clone()
            .open_session()
            .expect("mssql sessions still answer lazily");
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

    #[test]
    fn row_limit_bounds_are_documented() {
        assert_eq!(DEFAULT_MAX_ROWS, 5_000);
        assert_eq!(MAX_ROWS_LIMIT, 100_000);
    }

    #[test]
    fn edit_transaction_pins_dateformat_and_readback_uses_style_121() {
        assert!(
            EDIT_SETUP_BATCH.contains("SET DATEFORMAT ymd;"),
            "edit transactions must not depend on the login language"
        );

        let target = EditTarget {
            dialect: Dialect::TSql,
            database: Some("app".to_string()),
            schema: "dbo".to_string(),
            table: "events".to_string(),
            columns: vec![
                Some(EditColumn {
                    name: "moment".to_string(),
                    sql_type: "datetime".to_string(),
                    class: ValueClass::Temporal,
                    nullable: false,
                    editable: Err("primary key columns cannot be edited".to_string()),
                    comparable: false,
                }),
                Some(EditColumn {
                    name: "start_at".to_string(),
                    sql_type: "smalldatetime".to_string(),
                    class: ValueClass::Temporal,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "note".to_string(),
                    sql_type: "nvarchar(20)".to_string(),
                    class: ValueClass::Text,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
            ],
            key: vec![0],
        };
        let row = RowEdit {
            key: vec![CellValue::text("2026-12-17 12:34:56")],
            cells: vec![kestrel_core::CellEdit {
                col: 2,
                old: CellValue::Null,
                new: kestrel_core::EditValue::Text(Arc::from("updated")),
            }],
        };
        let sql = build_readback_sql(&target, &row).expect("readback sql");
        assert!(
            sql.contains("WHERE [moment] = CONVERT(datetime, @P1, 121)"),
            "{sql}"
        );
        assert_eq!(
            mssql_convert_expression("smalldatetime", "@P1"),
            "CONVERT(smalldatetime, @P1, 121)"
        );
    }

    fn empty_edit_batch(read_only: bool) -> EditBatch {
        EditBatch {
            target: Arc::new(EditTarget {
                dialect: Dialect::TSql,
                database: None,
                schema: "dbo".to_string(),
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
            .apply_edits(empty_edit_batch(false))
            .await
            .expect_err("read-only providers must reject edits");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
    }

    #[tokio::test]
    async fn read_only_batch_rejects_apply_edits_before_connecting() {
        let provider = offline(false);
        let err = provider
            .apply_edits(empty_edit_batch(true))
            .await
            .expect_err("read-only batches must be rejected");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
    }

    #[test]
    fn rowcount_is_applied_only_to_read_only_batches_on_writable_connections() {
        assert!(should_apply_rowcount("SELECT * FROM dbo.users", false));
        assert!(should_apply_rowcount(
            "WITH recent AS (SELECT 1 AS id) SELECT * FROM recent",
            false
        ));
        assert!(should_apply_rowcount(
            "SET NOCOUNT ON; SELECT * FROM dbo.users",
            false
        ));
        assert!(should_apply_rowcount(
            "UPDATE dbo.users SET active = 0",
            true
        ));

        assert!(!should_apply_rowcount(
            "UPDATE dbo.users SET active = 0",
            false
        ));
        assert!(!should_apply_rowcount("DELETE FROM dbo.users", false));
        assert!(!should_apply_rowcount(
            "INSERT INTO dbo.users (name) VALUES ('a')",
            false
        ));
        assert!(!should_apply_rowcount(
            "SELECT 1; DELETE FROM dbo.users",
            false
        ));
    }

    #[test]
    fn explain_batch_sequence_matches_estimated_and_actual_modes() {
        let estimated = explain_batches("SELECT 1", ExplainMode::Estimated);
        let estimated: Vec<(ExplainBatchRole, &str)> = estimated
            .iter()
            .map(|batch| (batch.role, batch.sql.as_str()))
            .collect();
        assert_eq!(
            estimated,
            vec![
                (ExplainBatchRole::Setup, "SET SHOWPLAN_XML ON"),
                (ExplainBatchRole::Statement, "SELECT 1"),
            ]
        );

        let actual = explain_batches("UPDATE dbo.users SET active = 0", ExplainMode::Actual);
        let actual: Vec<(ExplainBatchRole, &str)> = actual
            .iter()
            .map(|batch| (batch.role, batch.sql.as_str()))
            .collect();
        assert_eq!(
            actual,
            vec![
                (ExplainBatchRole::Setup, "SET XACT_ABORT ON; BEGIN TRAN;"),
                (ExplainBatchRole::Setup, "SET STATISTICS XML ON"),
                (
                    ExplainBatchRole::Statement,
                    "SET NOCOUNT ON;\nUPDATE dbo.users SET active = 0"
                ),
                (
                    ExplainBatchRole::Teardown,
                    "IF @@TRANCOUNT > 0 ROLLBACK TRAN"
                ),
            ]
        );
    }

    #[test]
    fn showplan_metadata_requires_one_exact_column() {
        let xml_type = tiberius::ColumnType::Xml;
        assert!(is_showplan_metadata(&[tiberius::Column::new(
            "Microsoft SQL Server 2005 XML Showplan".to_string(),
            xml_type,
        )]));
        assert!(!is_showplan_metadata(&[]));
        assert!(!is_showplan_metadata(&[
            tiberius::Column::new(
                "Microsoft SQL Server 2005 XML Showplan".to_string(),
                xml_type,
            ),
            tiberius::Column::new("extra".to_string(), tiberius::ColumnType::Int4),
        ]));
        assert!(!is_showplan_metadata(&[tiberius::Column::new(
            "plan".to_string(),
            xml_type,
        )]));
    }

    #[test]
    fn showplan_permission_error_262_is_formatted_for_users() {
        let formatted = explain_error_for_code(262, "SHOWPLAN permission denied in database 'app'")
            .expect("error 262 must map to a friendly message");
        assert!(formatted.contains("SHOWPLAN permission"), "{formatted}");
        assert!(
            formatted.contains("SHOWPLAN permission denied in database 'app'"),
            "{formatted}"
        );
        assert!(explain_error_for_code(208, "Invalid object name").is_none());
    }

    #[test]
    fn sql_admin_capability_exposes_mssql_object_kinds() {
        let provider = Arc::new(offline(false));
        let admin = provider
            .clone()
            .as_sql_admin()
            .expect("mssql must expose sql admin");
        assert_eq!(
            admin.admin_object_kinds(),
            &[
                AdminObjectKind::ServerPrincipals,
                AdminObjectKind::LinkedServers,
                AdminObjectKind::DatabasePrincipals,
            ]
        );
    }

    #[tokio::test]
    async fn apply_role_change_is_unsupported_for_mssql() {
        let provider = offline(false);
        let change = kestrel_core::RoleChange {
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
            .expect_err("mssql role changes are inspect-only");
        assert!(matches!(err, CoreError::Unsupported(_)), "{err:?}");
    }

    #[tokio::test]
    async fn explain_guard_failures_are_rejected_before_connecting() {
        let provider = offline(false);
        let empty = provider
            .explain(ExplainRequest::new("  \n", ExplainMode::Estimated))
            .await
            .expect_err("empty SQL must be rejected");
        assert!(matches!(empty, CoreError::Query(_)), "{empty:?}");

        let leading = provider
            .explain(ExplainRequest::new(
                "/* lead */ EXPLAIN SELECT 1",
                ExplainMode::Estimated,
            ))
            .await
            .expect_err("leading EXPLAIN must be rejected");
        assert!(matches!(leading, CoreError::Query(_)), "{leading:?}");

        let read_only = offline(true);
        let dml = read_only
            .explain(ExplainRequest::new(
                "DELETE FROM [dbo].[users]",
                ExplainMode::Actual,
            ))
            .await
            .expect_err("actual DML must be rejected on a read-only provider");
        assert!(matches!(dml, CoreError::ReadOnlyViolation(_)), "{dml:?}");

        let go = provider
            .explain(ExplainRequest::new(
                "SELECT 1\nGO\nSELECT 2",
                ExplainMode::Estimated,
            ))
            .await
            .expect_err("GO batch separator must be rejected");
        assert!(matches!(go, CoreError::Query(_)), "{go:?}");

        let showplan = provider
            .explain(ExplainRequest::new(
                "SET SHOWPLAN_XML OFF",
                ExplainMode::Estimated,
            ))
            .await
            .expect_err("SHOWPLAN token must be rejected");
        assert!(matches!(showplan, CoreError::Query(_)), "{showplan:?}");
    }

    #[test]
    fn default_database_open_error_appends_hint_only_when_database_is_omitted() {
        let make_open_err = || {
            CoreError::Auth(
                "SQL Server authentication failed: Cannot open database \"master\" requested by the login."
                    .to_string(),
            )
        };
        let hinted = annotate_default_database_error(make_open_err(), false);
        assert!(hinted.to_string().contains("Database field"), "{hinted}");

        let explicit = annotate_default_database_error(make_open_err(), true);
        assert!(
            !explicit.to_string().contains("Database field"),
            "{explicit}"
        );

        let bad_pass =
            CoreError::Auth("SQL Server authentication failed: Login failed for user 'sa'.".into());
        let unchanged = annotate_default_database_error(bad_pass, false);
        assert!(
            !unchanged.to_string().contains("Database field"),
            "{unchanged}"
        );
    }
}
