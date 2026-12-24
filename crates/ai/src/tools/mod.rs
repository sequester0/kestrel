//! Tool definitions, argument parsing and dispatch for the Kestrel agent.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kestrel_core::{
    AgentEvent, AgentLimits, AgentPolicy, AgentScope, ApprovalDecision, ApprovalKind,
    ApprovalPreview, CoreError, Dialect, LogLine, LogRequest, LogStreamProvider, ScopedConnection,
    ServiceKind, SqlProposal,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::policy;
use crate::redact;
use crate::render;
use crate::session::SessionCache;

pub(crate) mod cicd;
pub(crate) mod k8s;
pub(crate) mod kv;
pub(crate) mod mongo;
pub(crate) mod object;
pub(crate) mod queue;
pub(crate) mod sql;
pub(crate) mod workspace;

/// Result of a successful tool call, before evidence numbering and redaction.
#[derive(Debug)]
pub(crate) struct ToolOutput {
    pub title: String,
    pub body: String,
    pub truncated: bool,
    pub connection: Option<Uuid>,
    pub proposal: Option<SqlProposal>,
}

impl ToolOutput {
    pub(crate) fn text(
        title: impl Into<String>,
        body: impl Into<String>,
        connection: Option<Uuid>,
    ) -> Self {
        Self {
            title: title.into(),
            body: body.into(),
            truncated: false,
            connection,
            proposal: None,
        }
    }
}

/// Tool-level failure. `Cancelled` aborts the whole run; invalid input and other failures are
/// reported to the model.
#[derive(Debug)]
pub(crate) enum ToolError {
    InvalidInput(String),
    Failed(String),
    Cancelled,
}

impl ToolError {
    pub(crate) fn from_core(err: CoreError, cancel: &CancellationToken) -> Self {
        match err {
            CoreError::Cancelled if cancel.is_cancelled() => Self::Cancelled,
            CoreError::Cancelled => Self::Failed(
                "the operation was cancelled by the database (for example a statement timeout)"
                    .to_string(),
            ),
            other => Self::Failed(safe_core_error_message(&other)),
        }
    }
}

/// Returns a model-safe message for a core error, hiding connection and auth details.
pub(crate) fn safe_core_error_message(err: &CoreError) -> String {
    match err {
        CoreError::Connection(_) => {
            "database connection failed (host and connection details hidden)".to_string()
        }
        CoreError::Auth(_) => "database authentication failed (credentials hidden)".to_string(),
        other => other.to_string(),
    }
}

/// Tracks how many tool calls are currently blocked waiting for user approval.
///
/// Approval waits pause both per-tool and per-run timeouts so a user cannot cause a probe to
/// time out merely by taking longer than the timeout to review it.
pub(crate) struct ApprovalWaitTracker {
    waiting: AtomicUsize,
    tx: watch::Sender<bool>,
}

pub(crate) struct ApprovalWaitGuard<'a> {
    tracker: &'a ApprovalWaitTracker,
}

impl ApprovalWaitTracker {
    pub(crate) fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self {
            waiting: AtomicUsize::new(0),
            tx,
        }
    }

    pub(crate) fn begin(&self) -> ApprovalWaitGuard<'_> {
        if self.waiting.fetch_add(1, Ordering::SeqCst) == 0 {
            self.tx.send_replace(true);
        }
        ApprovalWaitGuard { tracker: self }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<bool> {
        self.tx.subscribe()
    }
}

impl Drop for ApprovalWaitGuard<'_> {
    fn drop(&mut self) {
        if self.tracker.waiting.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.tracker.tx.send_replace(false);
        }
    }
}

/// Shared state available to every tool invocation in one run.
pub(crate) struct ToolRunState {
    pub scope: AgentScope,
    pub policy: AgentPolicy,
    pub limits: AgentLimits,
    pub sessions: Arc<SessionCache>,
    pub events: mpsc::UnboundedSender<AgentEvent>,
    pub conversation_approvals: Mutex<HashSet<(Uuid, Option<String>)>>,
    pub conversation_prod_logs: AtomicBool,
    pub conversation_prod_data: AtomicBool,
    pub approval_serial: AsyncMutex<()>,
    pub approval_wait: ApprovalWaitTracker,
}

/// Executes a named tool with parsed JSON arguments.
pub(crate) async fn execute(
    name: &str,
    args: &Value,
    call_id: &str,
    state: &Arc<ToolRunState>,
    cancel: CancellationToken,
) -> Result<ToolOutput, ToolError> {
    match name {
        "list_connections" => workspace::list_connections(&state.scope),
        "sql_list_databases" => sql::list_databases(args, state, &cancel).await,
        "sql_list_tables" => sql::list_tables(args, state, &cancel).await,
        "sql_search_schema" => sql::search_schema(args, state, &cancel).await,
        "sql_describe" => sql::describe(args, state, &cancel).await,
        "sql_probe" => sql::probe(args, call_id, state, &cancel).await,
        "sql_explain" => sql::explain(args, state, &cancel).await,
        "sql_activity" => sql::activity(args, state, &cancel).await,
        "sql_propose" => sql::propose(args, state, &cancel).await,
        "queue_list" => queue::list(args, state, &cancel).await,
        "queue_describe" => queue::describe(args, state, &cancel).await,
        "queue_peek" => queue::peek(args, call_id, state, &cancel).await,
        "k8s_find" => k8s::find(args, state, &cancel).await,
        "k8s_describe" => k8s::describe(args, state, &cancel).await,
        "k8s_logs" => k8s::logs(args, call_id, state, &cancel).await,
        "redis_scan" => kv::scan(args, state, &cancel).await,
        "redis_get" => kv::get(args, call_id, state, &cancel).await,
        "redis_info" => kv::info(args, state, &cancel).await,
        "mongo_list_databases" => mongo::list_databases(args, state, &cancel).await,
        "mongo_list_collections" => mongo::list_collections(args, state, &cancel).await,
        "mongo_list_indexes" => mongo::list_indexes(args, state, &cancel).await,
        "mongo_find" => mongo::find(args, call_id, state, &cancel).await,
        "s3_list" => object::list(args, state, &cancel).await,
        "s3_read_text" => object::read_text(args, call_id, state, &cancel).await,
        "ci_list_jobs" => cicd::list_jobs(args, state, &cancel).await,
        "ci_list_builds" => cicd::list_builds(args, state, &cancel).await,
        "ci_describe_build" => cicd::describe_build(args, state, &cancel).await,
        "ci_build_log" => cicd::build_log(args, call_id, state, &cancel).await,
        other => Err(ToolError::Failed(format!(
            "unknown or unavailable tool `{other}`"
        ))),
    }
}

/// Human-readable label and scoped connection id for a `ToolStarted` event.
pub(crate) fn label_and_connection(
    name: &str,
    args: &Value,
    scope: &AgentScope,
) -> (String, Option<Uuid>) {
    let alias = args
        .get("connection")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|alias| !alias.is_empty());
    let connection = alias
        .and_then(|alias| policy::resolve_connection(scope, alias).ok())
        .map(|scoped| scoped.profile.id);
    let suffix = alias.map(|alias| format!(" ({alias})")).unwrap_or_default();
    let label = match name {
        "list_connections" => "Listing connections".to_string(),
        "sql_list_databases" => format!("Listing databases{suffix}"),
        "sql_list_tables" => format!("Listing tables{suffix}"),
        "sql_search_schema" => format!("Searching schema{suffix}"),
        "sql_describe" => format!("Describing objects{suffix}"),
        "sql_probe" => format!("Running SQL probe{suffix}"),
        "sql_explain" => format!("Estimating query plan{suffix}"),
        "sql_activity" => format!("Inspecting SQL activity{suffix}"),
        "sql_propose" => format!("Verifying SQL proposal{suffix}"),
        "queue_list" => format!("Listing queues{suffix}"),
        "queue_describe" => format!("Describing queue{suffix}"),
        "queue_peek" => format!("Peeking messages{suffix}"),
        "k8s_find" => format!("Finding Kubernetes resources{suffix}"),
        "k8s_describe" => format!("Describing Kubernetes resource{suffix}"),
        "k8s_logs" => format!("Streaming pod logs{suffix}"),
        "redis_scan" => format!("Scanning Redis keys{suffix}"),
        "redis_get" => format!("Reading Redis key{suffix}"),
        "redis_info" => format!("Reading Redis INFO{suffix}"),
        "mongo_list_databases" => format!("Listing MongoDB databases{suffix}"),
        "mongo_list_collections" => format!("Listing MongoDB collections{suffix}"),
        "mongo_list_indexes" => format!("Listing MongoDB indexes{suffix}"),
        "mongo_find" => format!("Reading MongoDB documents{suffix}"),
        "s3_list" => format!("Listing object storage{suffix}"),
        "s3_read_text" => format!("Reading object text{suffix}"),
        "ci_list_jobs" => format!("Listing CI jobs{suffix}"),
        "ci_list_builds" => format!("Listing CI builds{suffix}"),
        "ci_describe_build" => format!("Describing CI build{suffix}"),
        "ci_build_log" => format!("Streaming CI build log{suffix}"),
        _ => name.to_string(),
    };
    (label, connection)
}

/// OpenAI tool definitions advertised for the capabilities present in `scope`.
pub(crate) fn definitions(scope: &AgentScope) -> Vec<Value> {
    let mut tools = vec![json!({
        "type": "function",
        "function": {
            "name": "list_connections",
            "description": "List the connection aliases available in this conversation scope. All connection-scoped tools only accept these aliases.",
            "parameters": {
                "type": "object",
                "properties": {},
                "required": []
            }
        }
    })];

    if policy::scope_has_sql(scope) {
        let database_property = json!({
            "type": "string",
            "description": "Optional target database/catalog name; defaults to the connection's active database."
        });
        tools.extend([
            json!({
                "type": "function",
                "function": {
                    "name": "sql_list_databases",
                    "description": "List databases/catalogs visible to a SQL connection.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Connection alias from list_connections." }
                        },
                        "required": ["connection"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "sql_list_tables",
                    "description": "List tables and views grouped by schema. Use this for table/schema overview questions such as 'Describe tables & relationships' or 'what tables exist'.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Connection alias from list_connections." },
                            "database": database_property,
                            "schema": { "type": "string", "description": "Optional schema name to restrict the listing (for example public or dbo)." },
                            "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Maximum tables/views to list (1-200, default 100)." }
                        },
                        "required": ["connection"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "sql_search_schema",
                    "description": "Search tables, views and columns by terms using catalog metadata. Empty terms or wildcard-only terms (\"*\", \"%\") return up to 100 tables grouped by schema.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Connection alias from list_connections." },
                            "terms": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Case-insensitive table/column search terms; [] or [\"%\"] lists tables."
                            },
                            "database": database_property
                        },
                        "required": ["connection", "terms"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "sql_describe",
                    "description": "Describe up to 5 tables/views: columns, types, nullability, defaults, primary keys, indexes, foreign keys and row estimate.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Connection alias from list_connections." },
                            "objects": {
                                "type": "array",
                                "items": { "type": "string" },
                                "maxItems": 5,
                                "description": "Object names such as public.players or dbo.Players."
                            },
                            "database": database_property
                        },
                        "required": ["connection", "objects"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "sql_probe",
                    "description": "Execute one safe, read-only SELECT/WITH query to inspect rows. Requires user approval on Prod connections.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Connection alias from list_connections." },
                            "sql": { "type": "string", "description": "Single read-only SELECT or WITH statement." },
                            "purpose": { "type": "string", "description": "Short reason why these rows are needed." },
                            "database": database_property
                        },
                        "required": ["connection", "sql", "purpose"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "sql_explain",
                    "description": "Get a compact estimated execution plan for a safe read-only SELECT/WITH query without executing it.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Connection alias from list_connections." },
                            "sql": { "type": "string", "description": "Single read-only SELECT or WITH statement." },
                            "database": database_property
                        },
                        "required": ["connection", "sql"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "sql_activity",
                    "description": "Inspect active sessions, waits and blocking chains with a fixed read-only diagnostic query.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Connection alias from list_connections." },
                            "database": database_property
                        },
                        "required": ["connection"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "sql_propose",
                    "description": "Propose one final SQL statement. Verifies syntax and object names with an estimated plan before accepting it.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Connection alias from list_connections." },
                            "sql": { "type": "string", "description": "Single SQL statement to propose." },
                            "explanation": { "type": "string", "description": "Short explanation of what the SQL does." },
                            "database": database_property
                        },
                        "required": ["connection", "sql", "explanation"]
                    }
                }
            }),
        ]);
    }

    if policy::scope_has_kind(scope, ServiceKind::RabbitMq) {
        tools.extend([
            json!({
                "type": "function",
                "function": {
                    "name": "queue_list",
                    "description": "List RabbitMQ vhosts and queues with state, ready/unacked counts, consumers and message rates. Optional substring filter on queue name.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "RabbitMQ connection alias from list_connections." },
                            "vhost": { "type": "string", "description": "Optional virtual host; omit to inspect every vhost." },
                            "filter": { "type": "string", "description": "Optional case-insensitive substring matched against queue names." }
                        },
                        "required": ["connection"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "queue_describe",
                    "description": "Show detailed RabbitMQ queue diagnostics: queue type, state, ready/unacked counts, rates, policy, dead-letter settings, consumers and bindings.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "RabbitMQ connection alias from list_connections." },
                            "vhost": { "type": "string", "description": "Virtual host of the queue." },
                            "name": { "type": "string", "description": "Queue name." }
                        },
                        "required": ["connection", "vhost", "name"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "queue_peek",
                    "description": "Peek up to 5 messages from one RabbitMQ queue without acknowledging them. Blocked for quorum queues. Always requires explicit user approval per call because messages are marked as redelivered.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "RabbitMQ connection alias from list_connections." },
                            "vhost": { "type": "string", "description": "Virtual host of the queue." },
                            "name": { "type": "string", "description": "Queue name." },
                            "count": { "type": "integer", "minimum": 1, "maximum": 5, "description": "Number of messages to peek (1-5, default 1)." }
                        },
                        "required": ["connection", "vhost", "name"]
                    }
                }
            }),
        ]);
    }

    if policy::scope_has_kind(scope, ServiceKind::Kubernetes) {
        tools.extend([
            json!({
                "type": "function",
                "function": {
                    "name": "k8s_find",
                    "description": "List Kubernetes resources across namespaces: pods (default), deployments, services or namespaces. Filter by name substring and/or unhealthy status.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Kubernetes connection alias from list_connections." },
                            "kind": { "type": "string", "description": "Resource kind: pods, deployments, services or namespaces (default pods)." },
                            "name": { "type": "string", "description": "Optional case-insensitive substring matched against resource names." },
                            "unhealthy": { "type": "boolean", "description": "When true, only return unhealthy resources (warnings/errors, restarts, CrashLoopBackOff or non-Running pods)." }
                        },
                        "required": ["connection"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "k8s_describe",
                    "description": "Show the kubectl-describe-style diagnostics for one Kubernetes resource. Never returns the YAML manifest.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Kubernetes connection alias from list_connections." },
                            "kind": { "type": "string", "description": "Resource kind: pods, deployments, services, ..." },
                            "namespace": { "type": "string", "description": "Optional namespace; defaults to the connection's namespace." },
                            "name": { "type": "string", "description": "Resource name." }
                        },
                        "required": ["connection", "kind", "name"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "k8s_logs",
                    "description": "Fetch recent Kubernetes pod or deployment logs (non-following), optionally from the previous terminated container instance. Requires approval for Prod connections.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Kubernetes connection alias from list_connections." },
                            "kind": { "type": "string", "description": "Resource kind: pods or deployments." },
                            "namespace": { "type": "string", "description": "Optional namespace; defaults to the connection's namespace." },
                            "name": { "type": "string", "description": "Pod or deployment name." },
                            "container": { "type": "string", "description": "Optional container name." },
                            "tail": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Maximum trailing lines to fetch (1-200, default 200)." },
                            "previous": { "type": "boolean", "description": "When true, read logs from the previous terminated container instance." }
                        },
                        "required": ["connection", "kind", "name"]
                    }
                }
            }),
        ]);
    }

    if policy::scope_has_kind(scope, ServiceKind::Redis) {
        tools.extend([
            json!({
                "type": "function",
                "function": {
                    "name": "redis_scan",
                    "description": "Scan cached Redis keys matching a glob pattern in one logical database (max 50 keys).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Redis connection alias from list_connections." },
                            "pattern": { "type": "string", "description": "Optional Redis glob pattern (default '*')." },
                            "database": { "type": "integer", "minimum": 0, "description": "Optional logical database index (default connection database)." },
                            "count": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum keys to return (1-50, default 50)." }
                        },
                        "required": ["connection"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "redis_get",
                    "description": "Read one Redis key: type, TTL, collection size and a redacted/capped value preview. Requires approval on Prod connections and is blocked when never_send_row_values is enabled.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Redis connection alias from list_connections." },
                            "key": { "type": "string", "description": "Key to read." },
                            "database": { "type": "integer", "minimum": 0, "description": "Optional logical database index." }
                        },
                        "required": ["connection", "key"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "redis_info",
                    "description": "Read Redis INFO server statistics, optionally for one section. Allowed on all environments; output is redacted and capped.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Redis connection alias from list_connections." },
                            "section": { "type": "string", "description": "Optional INFO section such as server, memory or clients." }
                        },
                        "required": ["connection"]
                    }
                }
            }),
        ]);
    }

    if policy::scope_has_kind(scope, ServiceKind::MongoDb) {
        tools.extend([
            json!({
                "type": "function",
                "function": {
                    "name": "mongo_list_databases",
                    "description": "List databases visible to a MongoDB connection. Metadata only; allowed when never_send_row_values is enabled.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "MongoDB connection alias from list_connections." }
                        },
                        "required": ["connection"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "mongo_list_collections",
                    "description": "List collections in one MongoDB database with their type and estimated document count. Metadata only; allowed when never_send_row_values is enabled.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "MongoDB connection alias from list_connections." },
                            "database": { "type": "string", "description": "Database name." },
                            "filter": { "type": "string", "description": "Optional case-insensitive substring matched against collection names." }
                        },
                        "required": ["connection", "database"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "mongo_list_indexes",
                    "description": "List indexes of one MongoDB collection: name, keys, uniqueness, sparsity and TTL. Metadata only; allowed when never_send_row_values is enabled (partial filter expressions are then omitted).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "MongoDB connection alias from list_connections." },
                            "database": { "type": "string", "description": "Database name." },
                            "collection": { "type": "string", "description": "Collection name." }
                        },
                        "required": ["connection", "database", "collection"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "mongo_find",
                    "description": "Run a read-only find query against one MongoDB collection (default limit 10, max 20). Returns documents with sensitive fields redacted. Requires ProdDataRead approval on Prod connections and is blocked when never_send_row_values is enabled.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "MongoDB connection alias from list_connections." },
                            "database": { "type": "string", "description": "Database name." },
                            "collection": { "type": "string", "description": "Collection name." },
                            "filter": { "type": "string", "description": "Optional JSON/EJSON filter document, for example {\"status\":\"active\"}. $where, $function and $accumulator are rejected." },
                            "sort": { "type": "string", "description": "Optional JSON/EJSON sort document, for example {\"createdAt\":-1}." },
                            "projection": { "type": "string", "description": "Optional JSON/EJSON projection document." },
                            "limit": { "type": "integer", "minimum": 1, "maximum": 20, "description": "Maximum documents to return (1-20, default 10)." }
                        },
                        "required": ["connection", "database", "collection"]
                    }
                }
            }),
        ]);
    }

    if policy::scope_has_kind(scope, ServiceKind::Minio) {
        tools.extend([
            json!({
                "type": "function",
                "function": {
                    "name": "s3_list",
                    "description": "List MinIO/S3 buckets (when bucket is omitted) or objects/prefixes in a bucket (max 50).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "MinIO connection alias from list_connections." },
                            "bucket": { "type": "string", "description": "Optional bucket name; omit to list buckets." },
                            "prefix": { "type": "string", "description": "Optional object key prefix." },
                            "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum entries to return (1-50, default 50)." }
                        },
                        "required": ["connection"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "s3_read_text",
                    "description": "Read a UTF-8 text object from MinIO/S3 with secret redaction and byte cap (max 8192). Requires approval on Prod connections and is blocked when never_send_row_values is enabled.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "MinIO connection alias from list_connections." },
                            "bucket": { "type": "string", "description": "Bucket name." },
                            "key": { "type": "string", "description": "Object key." },
                            "max_bytes": { "type": "integer", "minimum": 1, "maximum": 8192, "description": "Maximum bytes to read (1-8192, default 8192)." }
                        },
                        "required": ["connection", "bucket", "key"]
                    }
                }
            }),
        ]);
    }

    if policy::scope_has_kind(scope, ServiceKind::Jenkins) {
        tools.extend([
            json!({
                "type": "function",
                "function": {
                    "name": "ci_list_jobs",
                    "description": "List Jenkins jobs with their last build status, optionally starting from a folder path and/or filtered by name substring.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Jenkins connection alias from list_connections." },
                            "folder": { "type": "string", "description": "Optional Jenkins folder path to list; omit for the root." },
                            "filter": { "type": "string", "description": "Optional case-insensitive substring matched against job names and paths." }
                        },
                        "required": ["connection"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "ci_list_builds",
                    "description": "List recent Jenkins builds of a job with number, result, timestamp and duration (max 10).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Jenkins connection alias from list_connections." },
                            "job": { "type": "string", "description": "Full Jenkins job path." },
                            "limit": { "type": "integer", "minimum": 1, "maximum": 10, "description": "Maximum builds to return (1-10, default 10)." }
                        },
                        "required": ["connection", "job"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "ci_describe_build",
                    "description": "Describe one Jenkins build: result, timestamps, causes, commits and redacted parameters.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Jenkins connection alias from list_connections." },
                            "job": { "type": "string", "description": "Full Jenkins job path." },
                            "number": { "type": "integer", "minimum": 1, "description": "Build number." }
                        },
                        "required": ["connection", "job", "number"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "ci_build_log",
                    "description": "Fetch the tail of a Jenkins build log (non-following, max 200 lines). Requires approval on Prod connections.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "connection": { "type": "string", "description": "Jenkins connection alias from list_connections." },
                            "job": { "type": "string", "description": "Full Jenkins job path." },
                            "number": { "type": "integer", "minimum": 1, "description": "Build number." },
                            "tail": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Maximum trailing lines to fetch (1-200, default 200)." }
                        },
                        "required": ["connection", "job", "number"]
                    }
                }
            }),
        ]);
    }

    tools
}

fn args_object(args: &Value) -> Result<&serde_json::Map<String, Value>, ToolError> {
    args.as_object()
        .ok_or_else(|| ToolError::Failed("tool arguments must be a JSON object".to_string()))
}

/// Resolves the `connection` alias argument against the scoped environment.
pub(crate) fn resolve_scoped(
    args: &Value,
    state: &ToolRunState,
) -> Result<ScopedConnection, ToolError> {
    let alias = required_string(args, "connection")?;
    policy::resolve_connection(&state.scope, &alias).map_err(ToolError::Failed)
}

/// Parses an optional non-negative integer argument.
pub(crate) fn optional_u64(args: &Value, key: &str) -> Result<Option<u64>, ToolError> {
    let object = args_object(args)?;
    let Some(value) = object.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    if let Some(number) = value.as_u64() {
        return Ok(Some(number));
    }
    if let Some(text) = value.as_str() {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if let Ok(parsed) = trimmed.parse::<u64>() {
            return Ok(Some(parsed));
        }
    }
    Err(ToolError::Failed(format!(
        "argument `{key}` must be a non-negative integer"
    )))
}

/// Parses an optional unsigned 32-bit integer argument.
pub(crate) fn optional_u32(args: &Value, key: &str) -> Result<Option<u32>, ToolError> {
    let Some(value) = optional_u64(args, key)? else {
        return Ok(None);
    };
    u32::try_from(value)
        .map(Some)
        .map_err(|_| ToolError::Failed(format!("argument `{key}` is out of range")))
}

/// Parses an optional boolean argument, accepting `"true"`/`"false"` strings as well.
pub(crate) fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>, ToolError> {
    let object = args_object(args)?;
    let Some(value) = object.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    if let Some(flag) = value.as_bool() {
        return Ok(Some(flag));
    }
    if let Some(text) = value.as_str() {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => return Ok(Some(true)),
            "false" | "0" | "no" => return Ok(Some(false)),
            _ => {}
        }
    }
    Err(ToolError::Failed(format!(
        "argument `{key}` must be a boolean"
    )))
}

/// Requires user approval according to `kind`, serializing prompts and pausing timeouts.
pub(crate) async fn require_approval(
    state: &Arc<ToolRunState>,
    call_id: &str,
    cancel: &CancellationToken,
    scoped: &ScopedConnection,
    kind: ApprovalKind,
    title: String,
    detail: String,
) -> Result<(), ToolError> {
    let approved = |state: &ToolRunState| match kind {
        ApprovalKind::ProdSqlProbe => state.policy.approved_prod_probes,
        ApprovalKind::ProdLogs => {
            state.policy.approved_prod_logs || state.conversation_prod_logs.load(Ordering::SeqCst)
        }
        ApprovalKind::ProdDataRead => {
            state.policy.approved_prod_data || state.conversation_prod_data.load(Ordering::SeqCst)
        }
        ApprovalKind::QueuePeek => false,
    };
    if approved(state) {
        return Ok(());
    }

    let _approval_wait = state.approval_wait.begin();
    let _serial = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ToolError::Cancelled),
        guard = state.approval_serial.lock() => guard,
    };
    if approved(state) {
        return Ok(());
    }

    let preview = ApprovalPreview {
        kind,
        title,
        detail,
        sql: None,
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
        ApprovalDecision::Once => Ok(()),
        ApprovalDecision::ThisConversation => {
            match kind {
                ApprovalKind::ProdLogs => {
                    state.conversation_prod_logs.store(true, Ordering::SeqCst);
                }
                ApprovalKind::ProdDataRead => {
                    state.conversation_prod_data.store(true, Ordering::SeqCst);
                }
                // Queue peeks always require an explicit per-call decision; SQL probes manage
                // their own per-connection grant inside `sql_probe`.
                ApprovalKind::QueuePeek | ApprovalKind::ProdSqlProbe => {}
            }
            Ok(())
        }
        ApprovalDecision::Deny => Err(ToolError::Failed(format!(
            "the user denied approval to {} on connection `{}`",
            approval_purpose(kind),
            scoped.profile.name
        ))),
    }
}

fn approval_purpose(kind: ApprovalKind) -> &'static str {
    match kind {
        ApprovalKind::ProdSqlProbe => "run a SQL probe on a Prod connection",
        ApprovalKind::ProdLogs => "read logs from a Prod connection",
        ApprovalKind::ProdDataRead => "read values from a Prod connection",
        ApprovalKind::QueuePeek => "peek messages from the queue",
    }
}

/// Builds a redacted, byte-capped tool output.
pub(crate) fn capped_redacted_text(
    title: impl Into<String>,
    raw_body: impl Into<String>,
    connection: Option<Uuid>,
    max_bytes: usize,
) -> ToolOutput {
    let body = redact::redact_secrets(&raw_body.into());
    let (body, truncated) = render::cap_bytes(&body, max_bytes);
    ToolOutput {
        title: title.into(),
        body,
        truncated,
        connection,
        proposal: None,
    }
}

/// Formats one log line for evidence output.
pub(crate) fn format_log_line(line: &LogLine) -> String {
    let mut out = String::new();
    if let Some(timestamp) = line.timestamp.as_deref() {
        out.push_str(timestamp.trim());
        out.push(' ');
    }
    if let Some(source) = line.source.as_deref() {
        out.push_str(source.trim());
        out.push_str(": ");
    }
    if line.is_stderr {
        out.push_str("[stderr] ");
    }
    out.push_str(&line.message);
    out
}

/// Headroom kept below `max_tool_result_bytes` for the `[E1] title` prefix the agent loop adds,
/// so tail-capped log output never loses its newest lines to that prefix.
pub(crate) const LOG_RESULT_PREFIX_HEADROOM_BYTES: usize = 256;

/// Maximum bytes of log lines buffered in memory while draining a stream (keeps the tail).
const MAX_BUFFERED_LOG_BYTES: usize = 64 * 1024;

/// Builds a redacted tool output that keeps the newest (tail) lines within `max_bytes`.
pub(crate) fn capped_redacted_tail_text(
    title: impl Into<String>,
    raw_body: impl Into<String>,
    connection: Option<Uuid>,
    max_bytes: usize,
) -> ToolOutput {
    let body = redact::redact_secrets(&raw_body.into());
    let budget = if max_bytes > LOG_RESULT_PREFIX_HEADROOM_BYTES {
        max_bytes - LOG_RESULT_PREFIX_HEADROOM_BYTES
    } else {
        max_bytes
    };
    let (body, truncated) = render::cap_bytes_tail(&body, budget);
    ToolOutput {
        title: title.into(),
        body,
        truncated,
        connection,
        proposal: None,
    }
}

/// Result of draining a non-following log stream.
#[derive(Debug)]
pub(crate) struct StreamedLogs {
    pub lines: Vec<String>,
    pub timed_out: bool,
    pub stream_errors: Vec<String>,
    pub omitted_earlier: bool,
}

/// Renders a [`StreamedLogs`] collection into a single text body with short diagnostic notes.
pub(crate) fn render_streamed_logs(outcome: &StreamedLogs) -> String {
    let mut raw = if outcome.lines.is_empty() {
        "(no log lines)".to_string()
    } else {
        outcome.lines.join("\n")
    };
    if outcome.omitted_earlier && !outcome.lines.is_empty() {
        raw.insert_str(0, "… (earlier log lines omitted)\n");
    }
    if outcome.timed_out && !outcome.lines.is_empty() {
        raw.push_str("\n… (log collection timed out)");
    }
    if !outcome.stream_errors.is_empty() {
        let shown = outcome
            .stream_errors
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        let more = outcome.stream_errors.len().saturating_sub(3);
        raw.push_str(&format!(
            "\n… {} log stream(s) skipped/errored: {}{}",
            outcome.stream_errors.len(),
            shown,
            if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            }
        ));
    }
    raw
}

/// Drains a non-following log stream until it ends, cancels or reaches `timeout`.
///
/// Errors from merged multi-container/multi-pod streams are collected as notes so lines from
/// healthy containers are preserved; only a stream that yields zero lines fails.
pub(crate) async fn stream_log_lines(
    provider: Arc<dyn LogStreamProvider>,
    request: LogRequest,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<StreamedLogs, ToolError> {
    // Cancel the provider-side stream immediately if this future is dropped (for example on a
    // tool timeout) instead of waiting for the provider task to notice a closed channel.
    let _cancel_guard = request.cancel.clone().drop_guard();
    let mut receiver = provider
        .stream_logs(request)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut lines: VecDeque<String> = VecDeque::new();
    let mut buffered_bytes = 0usize;
    let mut omitted_earlier = false;
    let mut stream_errors: Vec<String> = Vec::new();
    let mut timed_out = false;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ToolError::Cancelled),
            item = receiver.recv() => match item {
                Some(Ok(line)) => {
                    let mut formatted = format_log_line(&line);
                    if formatted.len() > MAX_BUFFERED_LOG_BYTES {
                        let (tail, _) = render::cap_bytes_tail(&formatted, MAX_BUFFERED_LOG_BYTES);
                        formatted = tail;
                    }
                    buffered_bytes += formatted.len();
                    lines.push_back(formatted);
                    while buffered_bytes > MAX_BUFFERED_LOG_BYTES {
                        if let Some(front) = lines.pop_front() {
                            buffered_bytes = buffered_bytes.saturating_sub(front.len());
                            omitted_earlier = true;
                        } else {
                            break;
                        }
                    }
                }
                Some(Err(err)) => {
                    if cancel.is_cancelled() {
                        return Err(ToolError::Cancelled);
                    }
                    let message =
                        shorten(&redact::redact_secrets(&err.to_string()), 200);
                    stream_errors.push(message);
                }
                None => break,
            },
            _ = tokio::time::sleep_until(deadline) => {
                timed_out = true;
                break;
            }
        }
    }
    let lines: Vec<String> = lines.into_iter().collect();
    if lines.is_empty() {
        if !stream_errors.is_empty() {
            return Err(ToolError::Failed(format!(
                "log stream failed before any lines arrived: {}",
                stream_errors.join("; ")
            )));
        }
        if timed_out {
            return Err(ToolError::Failed(
                "log collection timed out before any log lines arrived".to_string(),
            ));
        }
    }
    Ok(StreamedLogs {
        lines,
        timed_out,
        stream_errors,
        omitted_earlier,
    })
}

/// Time budget for collecting one log stream, kept below the enclosing tool timeout.
pub(crate) fn log_collect_timeout(tool_timeout: Duration) -> Duration {
    let millis = tool_timeout.as_millis().saturating_mul(4) / 5;
    Duration::from_millis(u64::try_from(millis.max(1)).unwrap_or(u64::MAX))
}

pub(crate) fn required_string(args: &Value, key: &str) -> Result<String, ToolError> {
    let object = args_object(args)?;
    let Some(value) = object.get(key) else {
        return Err(ToolError::Failed(format!(
            "missing required argument `{key}`"
        )));
    };
    let Some(text) = value.as_str() else {
        return Err(ToolError::Failed(format!(
            "argument `{key}` must be a string"
        )));
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(ToolError::Failed(format!(
            "argument `{key}` must not be empty"
        )));
    }
    Ok(trimmed.to_string())
}

pub(crate) fn optional_string(args: &Value, key: &str) -> Result<Option<String>, ToolError> {
    let object = args_object(args)?;
    let Some(value) = object.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(text) = value.as_str() else {
        return Err(ToolError::Failed(format!(
            "argument `{key}` must be a string"
        )));
    };
    let trimmed = text.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
}

pub(crate) fn string_array(
    args: &Value,
    key: &str,
    allow_single_string: bool,
) -> Result<Vec<String>, ToolError> {
    let object = args_object(args)?;
    let Some(value) = object.get(key) else {
        return Err(ToolError::Failed(format!(
            "missing required argument `{key}`"
        )));
    };
    let mut values = Vec::new();
    match value {
        Value::Array(items) => {
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(ToolError::Failed(format!(
                        "argument `{key}` must contain only strings"
                    )));
                };
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    values.push(trimmed.to_string());
                }
            }
        }
        Value::String(text) if allow_single_string => {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                values.push(trimmed.to_string());
            }
        }
        _ => {
            return Err(ToolError::Failed(format!(
                "argument `{key}` must be an array of strings"
            )));
        }
    }
    Ok(values)
}

/// Shortens `text` to at most `max_chars` chars, appending an ellipsis when cut.
pub(crate) fn shorten(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut shortened: String = text.chars().take(max_chars - 1).collect();
    shortened.push('…');
    shortened
}

/// Shared helper for SQL tools: resolve the connection alias and dialect.
pub(crate) fn resolve_sql(
    args: &Value,
    state: &ToolRunState,
) -> Result<(ScopedConnection, Dialect), ToolError> {
    let alias = required_string(args, "connection")?;
    let scoped = policy::resolve_connection(&state.scope, &alias).map_err(ToolError::Failed)?;
    let dialect = policy::dialect_for_kind(scoped.profile.kind)
        .ok_or_else(|| ToolError::Failed(format!("connection `{alias}` does not support SQL")))?;
    Ok((scoped, dialect))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{CoreResult, LogLine, LogRequest, LogTarget};

    enum ScriptItem {
        Line(String),
        Error(String),
    }

    struct ScriptedLogProvider {
        items: Vec<ScriptItem>,
        keep_open: bool,
        senders: Mutex<Vec<mpsc::Sender<CoreResult<LogLine>>>>,
        seen_cancel: Option<Arc<Mutex<Option<CancellationToken>>>>,
    }

    impl ScriptedLogProvider {
        fn new(items: Vec<ScriptItem>) -> Self {
            Self {
                items,
                keep_open: false,
                senders: Mutex::new(Vec::new()),
                seen_cancel: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl LogStreamProvider for ScriptedLogProvider {
        async fn stream_logs(
            &self,
            request: LogRequest,
        ) -> CoreResult<mpsc::Receiver<CoreResult<LogLine>>> {
            if let Some(slot) = &self.seen_cancel {
                *slot.lock().unwrap() = Some(request.cancel.clone());
            }
            let (sender, receiver) = mpsc::channel(32);
            if self.keep_open {
                self.senders.lock().unwrap().push(sender);
            } else {
                let items: Vec<CoreResult<LogLine>> = self
                    .items
                    .iter()
                    .map(|item| match item {
                        ScriptItem::Line(line) => Ok(LogLine::new(line.clone())),
                        ScriptItem::Error(message) => Err(CoreError::Connection(message.clone())),
                    })
                    .collect();
                tokio::spawn(async move {
                    for item in items {
                        if sender.send(item).await.is_err() {
                            break;
                        }
                    }
                });
            }
            Ok(receiver)
        }
    }

    #[tokio::test]
    async fn stream_log_lines_keeps_lines_when_one_merged_stream_errors() {
        let provider = Arc::new(ScriptedLogProvider::new(vec![
            ScriptItem::Error("sidecar container is not running".to_string()),
            ScriptItem::Line("app: first line".to_string()),
            ScriptItem::Line("app: second line".to_string()),
        ]));
        let cancel = CancellationToken::new();
        let request = LogRequest::new(LogTarget::new("api-0"), false, None, cancel.child_token());
        let outcome = stream_log_lines(provider, request, &cancel, Duration::from_secs(1))
            .await
            .expect("mixed stream must keep healthy container lines");
        assert_eq!(
            outcome.lines,
            vec![
                "app: first line".to_string(),
                "app: second line".to_string()
            ]
        );
        assert_eq!(outcome.stream_errors.len(), 1);
        assert!(
            outcome.stream_errors[0].contains("sidecar"),
            "{:?}",
            outcome.stream_errors
        );
        let rendered = render_streamed_logs(&outcome);
        assert!(rendered.contains("first line"), "{rendered}");
        assert!(rendered.contains("second line"), "{rendered}");
        assert!(rendered.contains("skipped/errored"), "{rendered}");
        assert!(rendered.contains("sidecar"), "{rendered}");
    }

    #[tokio::test]
    async fn stream_log_lines_fails_when_only_stream_errors_arrive() {
        let provider = Arc::new(ScriptedLogProvider::new(vec![ScriptItem::Error(
            "pod failed to start".to_string(),
        )]));
        let cancel = CancellationToken::new();
        let request = LogRequest::new(LogTarget::new("api-0"), false, None, cancel.child_token());
        let result = stream_log_lines(provider, request, &cancel, Duration::from_secs(1)).await;
        match result {
            Err(ToolError::Failed(message)) => {
                assert!(message.contains("before any lines"), "{message}");
                assert!(message.contains("pod failed to start"), "{message}");
            }
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stream_log_lines_times_out_with_no_lines_and_cancels_provider() {
        let seen = Arc::new(Mutex::new(None));
        let provider = Arc::new(ScriptedLogProvider {
            items: Vec::new(),
            keep_open: true,
            senders: Mutex::new(Vec::new()),
            seen_cancel: Some(seen.clone()),
        });
        let cancel = CancellationToken::new();
        let request = LogRequest::new(LogTarget::new("api-0"), false, None, cancel.child_token());
        let result = stream_log_lines(provider, request, &cancel, Duration::from_millis(20)).await;
        match result {
            Err(ToolError::Failed(message)) => {
                assert!(message.contains("timed out"), "{message}");
            }
            other => panic!("expected timeout failure, got {other:?}"),
        }
        let token = seen.lock().unwrap().take().expect("provider saw request");
        assert!(
            token.is_cancelled(),
            "dropping the stream must cancel the provider token"
        );
    }

    #[tokio::test]
    async fn stream_log_lines_bounds_buffered_bytes_and_keeps_newest_tail() {
        let mut items = (0..200)
            .map(|index| ScriptItem::Line(format!("line-{index} {}", "x".repeat(1000))))
            .collect::<Vec<_>>();
        items.push(ScriptItem::Line("newest-last-line".to_string()));
        let provider = Arc::new(ScriptedLogProvider::new(items));
        let cancel = CancellationToken::new();
        let request = LogRequest::new(LogTarget::new("api-0"), false, None, cancel.child_token());
        let outcome = stream_log_lines(provider, request, &cancel, Duration::from_secs(1))
            .await
            .expect("long stream");
        assert!(outcome.omitted_earlier);
        assert_eq!(
            outcome.lines.last().map(String::as_str),
            Some("newest-last-line")
        );
        assert!(
            !outcome.lines.iter().any(|line| line.starts_with("line-0 ")),
            "oldest line must be evicted"
        );
        let buffered: usize = outcome.lines.iter().map(String::len).sum();
        assert!(
            buffered <= MAX_BUFFERED_LOG_BYTES,
            "buffered {buffered} bytes exceeds cap"
        );
        let rendered = render_streamed_logs(&outcome);
        assert!(rendered.contains("newest-last-line"), "{rendered}");
        assert!(rendered.starts_with("… (earlier log lines omitted)\n"));
    }
}
