//! Connection provider traits and the data-transfer types they exchange with the UI.
//!
//! Concrete providers live in their own crates and are registered at startup through
//! [`ProviderRegistry`]. The UI only ever talks to the capability traits defined here, so it never
//! links a database or cloud SDK directly.

use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use tokio::sync::mpsc;
pub use tokio_util::sync::CancellationToken;

use crate::diagram::{DiagramSchema, DiagramScope};
use crate::document::DocumentProvider;
use crate::error::{CoreError, CoreResult};
use crate::object_info::ObjectDetails;
use crate::plan::{ExecutionPlan, ExplainRequest};
use crate::profile::{ConnectionProfile, ServiceKind};
use crate::resource::{ResourceKind, ResourceProvider, StatusLevel};
use crate::secrets::SecretStore;
use crate::shell::ShellContext;
use crate::sql_admin::SqlAdminProvider;
use crate::sql_edit::{EditBatch, EditOutcome, Editability};

/// Rejects an operation on a read-only connection.
///
/// Providers call this at the top of every mutating method so the read-only guarantee is enforced
/// in one place instead of being re-implemented (and potentially forgotten) per provider.
pub fn ensure_writable(read_only: bool) -> CoreResult<()> {
    if read_only {
        return Err(CoreError::ReadOnlyViolation(
            "Connection is read-only".into(),
        ));
    }
    Ok(())
}

/// A single value returned by a provider.
#[derive(Debug, Clone, PartialEq)]
pub enum CellValue {
    /// SQL `NULL` or a missing value.
    Null,
    /// Boolean.
    Bool(bool),
    /// Signed integer.
    Int(i64),
    /// Floating point number.
    Float(f64),
    /// UTF-8 text.
    Text(Arc<str>),
    /// Binary payload.
    Bytes(Arc<[u8]>),
    /// Vendor specific representation that Kestrel renders verbatim.
    Other(Arc<str>),
}

impl CellValue {
    /// Convenience constructor for text values.
    pub fn text(value: impl Into<Arc<str>>) -> Self {
        Self::Text(value.into())
    }

    /// Convenience constructor for free-form vendor values.
    pub fn other(value: impl Into<Arc<str>>) -> Self {
        Self::Other(value.into())
    }

    /// Whether this value is [`CellValue::Null`].
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

impl fmt::Display for CellValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("NULL"),
            Self::Bool(value) => write!(f, "{value}"),
            Self::Int(value) => write!(f, "{value}"),
            Self::Float(value) => write!(f, "{value}"),
            Self::Text(value) | Self::Other(value) => f.write_str(value),
            Self::Bytes(value) => write!(f, "<{} bytes>", value.len()),
        }
    }
}

/// Description of a result-set column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMeta {
    /// Column name as reported by the server.
    pub name: String,
    /// Server type name, when known.
    pub type_name: Option<String>,
    /// `Some(true)` when the column is nullable, `None` when unknown.
    pub nullable: Option<bool>,
}

impl ColumnMeta {
    /// Creates a column description with unknown type/nullability.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            type_name: None,
            nullable: None,
        }
    }
}

/// Reference to a table, view or similar relation on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    /// Schema/namespace, when the server has one.
    pub schema: Option<String>,
    /// Relation name.
    pub name: String,
    /// Relation kind as reported by the server (`"table"`, `"view"`, ...).
    pub kind: String,
    /// Estimated row count, when the server exposes one (`None` when unknown).
    pub row_estimate: Option<u64>,
}

impl TableRef {
    /// Creates a plain table reference without a schema.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            schema: None,
            name: name.into(),
            kind: "table".to_string(),
            row_estimate: None,
        }
    }
}

/// Kind of a stored routine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RoutineKind {
    /// A function returning a value or table.
    Function,
    /// A stored procedure.
    Procedure,
}

/// Reference to a function or stored procedure on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineRef {
    /// Schema/namespace, when the server has one.
    pub schema: Option<String>,
    /// Routine name.
    pub name: String,
    /// Whether this routine is a function or a procedure.
    pub kind: RoutineKind,
    /// Identity arguments used to tell overloads apart (PostgreSQL); `None` on MSSQL.
    pub arguments: Option<String>,
    /// Return type as reported by the server, when known.
    pub return_type: Option<String>,
}

/// Reference to a sequence on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceRef {
    /// Schema/namespace, when the server has one.
    pub schema: Option<String>,
    /// Sequence name.
    pub name: String,
    /// Sequence data type.
    pub data_type: String,
    /// Initial value as a string, since servers may expose arbitrary-precision numbers.
    pub start_value: Option<String>,
    /// Increment step as a string.
    pub increment: Option<String>,
    /// Current value when the server exposes one (MSSQL in Phase 1).
    pub current_value: Option<String>,
}

/// Materialized result of a query.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TabularResult {
    /// Column descriptions in select order.
    pub columns: Vec<ColumnMeta>,
    /// Row-major values; every row has `columns.len()` entries.
    pub rows: Vec<Vec<CellValue>>,
    /// Number of affected rows for statements that do not return a result set.
    pub rows_affected: Option<u64>,
    /// Whether the provider stopped early because of a row limit.
    pub truncated: bool,
    /// Inline-editability metadata for this result set.
    pub editability: Editability,
    /// Schema of table names without one when the query ran.
    ///
    /// `None` when the provider does not report it or cannot tell which table was read.
    pub default_schema: Option<String>,
}

impl TabularResult {
    /// Creates a result set from columns and rows.
    pub fn new(columns: Vec<ColumnMeta>, rows: Vec<Vec<CellValue>>) -> Self {
        Self {
            columns,
            rows,
            rows_affected: None,
            truncated: false,
            editability: Editability::Unknown,
            default_schema: None,
        }
    }

    /// Empty result with no columns and no rows.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Number of rows in the result set.
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }
}

/// A query submitted to a [`SqlProvider`].
#[derive(Debug, Clone)]
pub struct QueryRequest {
    /// SQL text.
    pub sql: String,
    /// Bound parameters, when the provider supports them.
    pub params: Vec<CellValue>,
    /// Maximum number of rows to return.
    pub max_rows: Option<usize>,
    /// Optional deadline for the whole query.
    pub timeout: Option<Duration>,
    /// Token used to cancel the query.
    pub cancel: Option<CancellationToken>,
    /// Requests a read-only execution even when the connection itself is writable.
    pub read_only: bool,
    /// Whether the provider should resolve inline-edit target metadata for this query.
    pub resolve_edit_target: bool,
}

impl QueryRequest {
    /// Creates a request for the given SQL text.
    pub fn new(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            params: Vec::new(),
            max_rows: None,
            timeout: None,
            cancel: None,
            read_only: false,
            resolve_edit_target: false,
        }
    }

    /// Attaches bound parameters.
    pub fn with_params(mut self, params: Vec<CellValue>) -> Self {
        self.params = params;
        self
    }

    /// Caps the number of returned rows.
    pub fn with_max_rows(mut self, max_rows: usize) -> Self {
        self.max_rows = Some(max_rows);
        self
    }

    /// Sets a query deadline.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sets the cancellation token.
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Requests a read-only execution independent of the connection default.
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Requests inline-edit target resolution for this query.
    pub fn with_resolve_edit_target(mut self, resolve_edit_target: bool) -> Self {
        self.resolve_edit_target = resolve_edit_target;
        self
    }

    /// Whether this request must run read-only, combining the connection flag with the ad-hoc
    /// request flag.
    pub fn effective_read_only(&self, provider_read_only: bool) -> bool {
        provider_read_only || self.read_only
    }
}

/// Identifies what a log stream should read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogTarget {
    /// Resource kind the target refers to, when the provider browses generic resources.
    pub kind: Option<ResourceKind>,
    /// Namespace/project/job folder, when applicable.
    pub namespace: Option<String>,
    /// Pod/deployment/build name.
    pub name: String,
    /// Container name, when the target is a pod with multiple containers.
    pub container: Option<String>,
}

impl LogTarget {
    /// Creates a target with only a name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            kind: None,
            namespace: None,
            name: name.into(),
            container: None,
        }
    }

    /// Sets the resource kind.
    pub fn with_kind(mut self, kind: ResourceKind) -> Self {
        self.kind = Some(kind);
        self
    }

    /// Sets the namespace.
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }

    /// Sets the container.
    pub fn with_container(mut self, container: impl Into<String>) -> Self {
        self.container = Some(container.into());
        self
    }
}

/// Parameters of a log streaming request.
#[derive(Debug, Clone)]
pub struct LogRequest {
    /// Source of the log lines.
    pub target: LogTarget,
    /// Whether to keep following the stream after reaching the current end.
    pub follow: bool,
    /// Number of trailing lines to return, when the provider supports it.
    pub tail_lines: Option<usize>,
    /// Whether to read logs of the previous container instance (pod restart).
    pub previous: bool,
    /// Token used to cancel the stream.
    pub cancel: CancellationToken,
}

impl LogRequest {
    /// Creates a request with `previous` set to `false`.
    pub fn new(
        target: LogTarget,
        follow: bool,
        tail_lines: Option<usize>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            target,
            follow,
            tail_lines,
            previous: false,
            cancel,
        }
    }

    /// Requests logs from the previous (terminated) container instance.
    pub fn with_previous(mut self, previous: bool) -> Self {
        self.previous = previous;
        self
    }
}

/// A single log line emitted by a [`LogStreamProvider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// Server provided timestamp, as an opaque string.
    pub timestamp: Option<String>,
    /// Source of the line (pod, container, build step, ...).
    pub source: Option<String>,
    /// Log text, without the trailing newline.
    pub message: String,
    /// Whether the line arrived on stderr.
    pub is_stderr: bool,
}

impl LogLine {
    /// Creates a plain stdout line with no timestamp or source.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            timestamp: None,
            source: None,
            message: message.into(),
            is_stderr: false,
        }
    }
}

/// Time-to-live policy applied when writing a key with [`KeyValueProvider::set`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KvTtl {
    /// Leave the existing TTL untouched (Redis `KEEPTTL`).
    Keep,
    /// Persist the key without expiry (Redis `PERSIST`).
    Persist,
    /// Expire the key after this many seconds.
    ExpireIn(u64),
}

/// One logical database/keyspace inside a key/value backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvDatabase {
    /// Backend specific database index (Redis uses 0-based integers).
    pub index: u32,
    /// Number of keys, when the backend reports it.
    pub keys: Option<u64>,
}

/// One page of a key scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyScanPage {
    /// Keys matched by the pattern.
    pub keys: Vec<String>,
    /// Cursor for the next page; `None` when the scan is complete.
    pub cursor: Option<String>,
}

/// A key/value entry read from a [`KeyValueProvider`].
#[derive(Debug, Clone, PartialEq)]
pub struct KvValue {
    /// Raw value.
    pub value: CellValue,
    /// Remaining time to live in seconds, when the backend supports it.
    pub ttl_secs: Option<i64>,
    /// Backend specific type name (`"string"`, `"hash"`, `"list"`, ...).
    pub type_name: String,
    /// Whether the value was cut off because it exceeded the requested byte limit.
    pub truncated: bool,
    /// Size of the full value in bytes, when the backend reports it.
    ///
    /// Strictly a byte size; collection element counts live in [`KvValue::item_count`].
    pub size: Option<u64>,
    /// Number of elements in the collection, when the backend reports it.
    pub item_count: Option<u64>,
}

impl KvValue {
    /// Creates a value with no TTL, not truncated and unknown size/count.
    pub fn new(value: CellValue, type_name: impl Into<String>) -> Self {
        Self {
            value,
            ttl_secs: None,
            type_name: type_name.into(),
            truncated: false,
            size: None,
            item_count: None,
        }
    }
}

/// An object or virtual folder inside an object-storage bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectEntry {
    /// Full object key (or common prefix when `is_prefix` is true).
    pub key: String,
    /// Size in bytes; `0` for prefixes.
    pub size: u64,
    /// Last modification timestamp as an opaque string, when known.
    pub modified: Option<String>,
    /// Whether this entry is a virtual folder produced by delimiter based listing.
    pub is_prefix: bool,
}

/// A live connection to an infrastructure service.
#[async_trait]
pub trait ConnectionProvider: Send + Sync + 'static {
    /// Id of the profile this provider was created from.
    fn id(&self) -> Uuid;

    /// Service kind of the connection.
    fn kind(&self) -> ServiceKind;

    /// Whether write operations are blocked on this connection.
    fn read_only(&self) -> bool;

    /// Performs a lightweight round-trip to verify the connection is usable.
    async fn test_connection(&self) -> CoreResult<()>;

    /// Releases network resources and background tasks.
    async fn disconnect(&self) -> CoreResult<()>;

    /// Returns the SQL capability, when the provider implements it.
    fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        None
    }

    /// Returns the server administration capability, when the provider implements it.
    fn as_sql_admin(self: Arc<Self>) -> Option<Arc<dyn SqlAdminProvider>> {
        None
    }

    /// Returns the log streaming capability, when the provider implements it.
    fn as_logs(self: Arc<Self>) -> Option<Arc<dyn LogStreamProvider>> {
        None
    }

    /// Returns the key/value capability, when the provider implements it.
    fn as_kv(self: Arc<Self>) -> Option<Arc<dyn KeyValueProvider>> {
        None
    }

    /// Returns the object storage capability, when the provider implements it.
    fn as_object(self: Arc<Self>) -> Option<Arc<dyn ObjectStorageProvider>> {
        None
    }

    /// Read-only Kafka topic and partition access.
    fn as_kafka(self: Arc<Self>) -> Option<Arc<dyn crate::KafkaProvider>> {
        None
    }

    /// Returns the queue capability, when the provider implements it.
    fn as_queue(self: Arc<Self>) -> Option<Arc<dyn QueueProvider>> {
        None
    }

    /// Returns the CI/CD capability, when the provider implements it.
    fn as_cicd(self: Arc<Self>) -> Option<Arc<dyn CiCdProvider>> {
        None
    }

    /// Returns the generic resource browsing capability, when the provider implements it.
    fn as_resources(self: Arc<Self>) -> Option<Arc<dyn ResourceProvider>> {
        None
    }

    /// Returns the document database capability, when the provider implements it.
    fn as_document(self: Arc<Self>) -> Option<Arc<dyn DocumentProvider>> {
        None
    }
}

/// SQL execution capability.
#[async_trait]
pub trait SqlProvider: Send + Sync + 'static {
    /// Lists databases/catalogs visible to the connection.
    async fn list_databases(&self) -> CoreResult<Vec<String>>;

    /// Opens an independent execution session that shares this provider's catalog connection.
    ///
    /// Performs no I/O. `None` means the provider has no per-session execution state.
    fn open_session(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        None
    }

    /// Lists tables/views, optionally limited to one schema.
    async fn list_tables(&self, schema: Option<&str>) -> CoreResult<Vec<TableRef>>;

    /// Describes the columns of a relation.
    async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>>;

    /// Returns detailed metadata for a database object.
    async fn describe_object(&self, _name: &str) -> CoreResult<ObjectDetails> {
        Err(CoreError::Unsupported(
            "object inspection is not supported by this provider",
        ))
    }

    /// Loads the tables and relationships required to render an ER diagram.
    async fn load_diagram(&self, _scope: DiagramScope) -> CoreResult<DiagramSchema> {
        Err(CoreError::Unsupported(
            "ER diagrams are not supported by this provider",
        ))
    }

    /// Executes a query and materializes the result set.
    ///
    /// Implementations must reject write statements when `read_only` is set on the connection.
    async fn execute(&self, request: QueryRequest) -> CoreResult<TabularResult>;

    /// Produces a parsed visual execution plan for `request`.
    async fn explain(&self, _req: ExplainRequest) -> CoreResult<ExecutionPlan> {
        Err(CoreError::Unsupported(
            "execution plans are not supported by this provider",
        ))
    }

    /// Builds the SQL used to preview `limit` rows of `table`.
    fn preview_sql(&self, table: &TableRef, limit: usize) -> String {
        crate::sql_util::select_preview(table, limit)
    }

    /// Applies inline cell edits transactionally and returns the read-back values.
    async fn apply_edits(&self, _batch: EditBatch) -> CoreResult<EditOutcome> {
        Err(CoreError::Unsupported(
            "inline editing is not supported by this provider",
        ))
    }

    /// Lists functions and procedures, optionally limited to one schema.
    async fn list_routines(&self, _schema: Option<&str>) -> CoreResult<Vec<RoutineRef>> {
        Err(CoreError::Unsupported(
            "routine listing is not supported by this provider",
        ))
    }

    /// Lists sequences, optionally limited to one schema.
    async fn list_sequences(&self, _schema: Option<&str>) -> CoreResult<Vec<SequenceRef>> {
        Err(CoreError::Unsupported(
            "sequence listing is not supported by this provider",
        ))
    }

    /// Returns the `CREATE` definition for one routine.
    async fn get_routine_definition(&self, _routine: &RoutineRef) -> CoreResult<String> {
        Err(CoreError::Unsupported(
            "routine definitions are not supported by this provider",
        ))
    }
}

/// Live log streaming capability. Implementations stream into an `mpsc` channel so the UI can
/// render tokens as they arrive.
#[async_trait]
pub trait LogStreamProvider: Send + Sync + 'static {
    /// Starts streaming logs for `request`.
    ///
    /// The returned receiver yields lines until the source ends, cancellation is triggered or an
    /// error occurs. The provider must return quickly and read the stream on a spawned task.
    async fn stream_logs(
        &self,
        request: LogRequest,
    ) -> CoreResult<mpsc::Receiver<CoreResult<LogLine>>>;
}

/// Key/value browsing and editing capability.
///
/// A provider opened for a specific database index (Redis logical database) can be obtained with
/// [`KeyValueProvider::for_database`]; the returned handle shares the underlying connection and
/// keeps the same read-only policy.
#[async_trait]
pub trait KeyValueProvider: Send + Sync + 'static {
    /// Lists the databases/keyspaces visible to the connection.
    async fn list_databases(&self) -> CoreResult<Vec<KvDatabase>>;

    /// Returns a handle scoped to one database index.
    async fn for_database(&self, index: u32) -> CoreResult<Arc<dyn KeyValueProvider>>;

    /// Scans keys matching `pattern` (an empty pattern matches everything), starting at `cursor`.
    ///
    /// Returns at most `limit` keys and the cursor for the next page (`None` when the scan is
    /// complete).
    async fn scan(
        &self,
        pattern: &str,
        cursor: Option<String>,
        limit: usize,
    ) -> CoreResult<KeyScanPage>;

    /// Reads a single key, truncating the value at `max_bytes` when it is larger.
    async fn get(&self, key: &str, max_bytes: Option<usize>) -> CoreResult<Option<KvValue>>;

    /// Writes a value, applying `ttl` to the key.
    async fn set(&self, key: &str, value: String, ttl: KvTtl) -> CoreResult<()>;

    /// Deletes one or more keys, returning how many existed and were removed.
    async fn delete(&self, keys: &[String]) -> CoreResult<u64>;

    /// Returns the Redis `INFO` output, optionally narrowed to one section.
    async fn server_info(&self, _section: Option<&str>) -> CoreResult<String> {
        Err(CoreError::Unsupported(
            "server info is not supported by this provider",
        ))
    }
}

/// A downloaded object, possibly truncated at the requested byte limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectData {
    /// Object bytes, truncated when `truncated` is true.
    pub bytes: Vec<u8>,
    /// Content type reported by the server, when known.
    pub content_type: Option<String>,
    /// Full object size in bytes, independent of truncation.
    pub size: u64,
    /// Whether `bytes` was cut off because it exceeded the requested limit.
    pub truncated: bool,
}

/// Object storage browsing and editing capability.
#[async_trait]
pub trait ObjectStorageProvider: Send + Sync + 'static {
    /// Lists buckets.
    async fn list_buckets(&self) -> CoreResult<Vec<String>>;

    /// Lists objects under `prefix`, starting at `cursor`.
    ///
    /// Returns the entries found and the cursor for the next page (`None` when the listing is
    /// done).
    async fn list_objects(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> CoreResult<(Vec<ObjectEntry>, Option<String>)>;

    /// Downloads an object, truncating it at `max_bytes` when it is larger.
    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
        max_bytes: Option<u64>,
    ) -> CoreResult<ObjectData>;

    /// Uploads an object.
    async fn put_object(
        &self,
        bucket: &str,
        key: &str,
        bytes: Vec<u8>,
        content_type: Option<&str>,
    ) -> CoreResult<()>;

    /// Deletes an object.
    async fn delete_object(&self, bucket: &str, key: &str) -> CoreResult<()>;
}

/// A message queue managed by a [`QueueProvider`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueInfo {
    /// Queue name.
    pub name: String,
    /// Virtual host the queue belongs to.
    pub vhost: String,
    /// Backend state (`"running"`, `"idle"`, ...).
    pub state: String,
    /// Whether the queue survives a broker restart.
    pub durable: bool,
    /// Messages waiting to be delivered.
    pub messages_ready: u64,
    /// Messages delivered but not yet acknowledged.
    pub messages_unacked: u64,
    /// Number of attached consumers.
    pub consumers: u64,
    /// Publish rate in messages per second, when the broker reports it.
    pub publish_rate: Option<f64>,
    /// Delivery rate in messages per second, when the broker reports it.
    pub deliver_rate: Option<f64>,
    /// Backend queue type (for RabbitMQ: `"classic"`, `"quorum"`, `"stream"`), when known.
    #[serde(default)]
    pub queue_type: Option<String>,
}

impl QueueInfo {
    /// Whether this is a quorum queue, where requeueing increments the delivery count.
    pub fn is_quorum(&self) -> bool {
        self.queue_type
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("quorum"))
    }
}

/// Consumer attached to a queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueConsumerInfo {
    /// Consumer tag reported by the broker.
    pub tag: String,
    /// Name of the channel the consumer is attached to.
    pub channel_name: String,
    /// Peer host of the consuming connection, when known.
    pub peer_host: Option<String>,
    /// Prefetch count configured on the consumer channel.
    pub prefetch_count: Option<u32>,
    /// Whether deliveries on this consumer require acknowledgement.
    pub ack_required: bool,
}

/// Binding from an exchange to a queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueBindingInfo {
    /// Source exchange name.
    pub source: String,
    /// Routing key of the binding.
    pub routing_key: String,
}

/// Detailed diagnostics for one queue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueDetails {
    /// Virtual host the queue belongs to.
    pub vhost: String,
    /// Queue name.
    pub name: String,
    /// Queue type (`classic`, `quorum`, ...), when known.
    pub queue_type: Option<String>,
    /// Broker state (`running`, `idle`, ...), when reported.
    pub state: Option<String>,
    /// Messages waiting to be delivered.
    pub messages_ready: u64,
    /// Messages delivered but not yet acknowledged.
    pub messages_unacked: u64,
    /// Publish rate in messages per second, when reported.
    pub publish_rate: Option<f64>,
    /// Delivery rate in messages per second, when reported.
    pub deliver_rate: Option<f64>,
    /// Acknowledgement rate in messages per second, when reported.
    pub ack_rate: Option<f64>,
    /// Policy applied to the queue, when any.
    pub policy: Option<String>,
    /// Dead-letter exchange configured on the queue, when any.
    pub dead_letter_exchange: Option<String>,
    /// Dead-letter routing key configured on the queue, when any.
    pub dead_letter_routing_key: Option<String>,
    /// Consumers currently attached to the queue.
    pub consumers: Vec<QueueConsumerInfo>,
    /// Bindings targeting the queue.
    pub bindings: Vec<QueueBindingInfo>,
}

/// An exchange managed by a [`QueueProvider`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeInfo {
    /// Exchange name.
    pub name: String,
    /// Virtual host the exchange belongs to.
    pub vhost: String,
    /// Exchange type (`"direct"`, `"fanout"`, `"topic"`, `"headers"`).
    pub kind: String,
    /// Whether the exchange survives a broker restart.
    pub durable: bool,
    /// Whether the exchange is internal (not publishable by clients).
    pub internal: bool,
}

/// A message read without acknowledging it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeekedMessage {
    /// Message body, already decoded to text when possible.
    pub payload: String,
    /// Encoding of `payload` (`"string"` or `"base64"`).
    pub payload_encoding: String,
    /// Exchange the message was published to.
    pub exchange: String,
    /// Routing key used for the message.
    pub routing_key: String,
    /// Whether the broker flagged the message as redelivered.
    pub redelivered: bool,
    /// Message headers and properties, already stringified for display.
    pub properties: Vec<(String, String)>,
}

/// A message to publish through a [`QueueProvider`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishRequest {
    /// Routing key used by the exchange.
    pub routing_key: String,
    /// Message body.
    pub payload: String,
    /// Optional message headers.
    pub headers: Vec<(String, String)>,
    /// Optional content type (`application/json`, ...).
    pub content_type: Option<String>,
}

/// Result of a publish operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishOutcome {
    /// Whether the broker routed the message to at least one queue.
    pub routed: bool,
}

/// Queue browsing and publishing capability.
#[async_trait]
pub trait QueueProvider: ConnectionProvider {
    /// Lists virtual hosts.
    async fn list_vhosts(&self) -> CoreResult<Vec<String>>;

    /// Lists queues in `vhost`.
    async fn list_queues(&self, vhost: &str) -> CoreResult<Vec<QueueInfo>>;

    /// Lists exchanges in `vhost`.
    async fn list_exchanges(&self, vhost: &str) -> CoreResult<Vec<ExchangeInfo>>;

    /// Reads up to `count` messages from `queue` without acknowledging them.
    async fn peek_messages(
        &self,
        vhost: &str,
        queue: &str,
        count: usize,
    ) -> CoreResult<Vec<PeekedMessage>>;

    /// Publishes `request` through `exchange` in `vhost`.
    async fn publish_message(
        &self,
        vhost: &str,
        exchange: &str,
        request: PublishRequest,
    ) -> CoreResult<PublishOutcome>;

    /// Returns detailed diagnostics for one queue.
    async fn describe_queue(&self, _vhost: &str, _name: &str) -> CoreResult<QueueDetails> {
        Err(CoreError::Unsupported(
            "queue details are not supported by this provider",
        ))
    }
}

/// Status of a CI job or build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildStatus {
    /// The build finished successfully.
    Success,
    /// The build finished with test failures or warnings.
    Unstable,
    /// The build failed.
    Failure,
    /// The build was cancelled before finishing.
    Aborted,
    /// The job has never been built.
    NotBuilt,
    /// The build is currently running.
    Running,
    /// The job is disabled.
    Disabled,
    /// The status could not be determined.
    Unknown,
}

impl BuildStatus {
    /// Severity bucket the UI colors a row with.
    pub fn status_level(self) -> StatusLevel {
        match self {
            Self::Success => StatusLevel::Ok,
            Self::Unstable | Self::Aborted => StatusLevel::Warning,
            Self::Failure => StatusLevel::Error,
            Self::Running => StatusLevel::Progressing,
            Self::NotBuilt | Self::Disabled | Self::Unknown => StatusLevel::Unknown,
        }
    }

    /// Human readable label used by the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Success => "Success",
            Self::Unstable => "Unstable",
            Self::Failure => "Failure",
            Self::Aborted => "Aborted",
            Self::NotBuilt => "Not Built",
            Self::Running => "Running",
            Self::Disabled => "Disabled",
            Self::Unknown => "Unknown",
        }
    }
}

/// One job or folder in the CI job tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSummary {
    /// Short job name shown in the tree.
    pub name: String,
    /// Full job path, used for build and trigger calls.
    pub full_name: String,
    /// Whether this entry is a folder rather than a buildable job.
    pub is_folder: bool,
    /// Status of the last build.
    pub status: BuildStatus,
    /// Number of the last build, when the job has one.
    pub last_build: Option<u64>,
}

/// One build of a CI job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildSummary {
    /// Build number.
    pub number: u64,
    /// Current or final status.
    pub status: BuildStatus,
    /// Whether the build is still running.
    pub building: bool,
    /// Start timestamp in milliseconds since the Unix epoch.
    pub timestamp_ms: Option<i64>,
    /// Build duration in milliseconds, when it finished.
    pub duration_ms: Option<u64>,
    /// Display name (`#42`, `nightly`, ...), when the server reports one.
    pub display_name: Option<String>,
}

/// Result of triggering a build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerOutcome {
    /// Queue item URL returned by the CI server, when it reports one.
    pub queue_url: Option<String>,
}

/// One build parameter with its rendered value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildParameter {
    /// Parameter name.
    pub name: String,
    /// Parameter value; secret-like values are redacted.
    pub value: String,
}

/// One commit included in a build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildCommit {
    /// Commit id / revision.
    pub id: String,
    /// Author display name.
    pub author: String,
    /// Commit message.
    pub message: String,
}

/// Detailed diagnostics for one build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildDetails {
    /// Full job path the build belongs to.
    pub job: String,
    /// Build number.
    pub number: u64,
    /// Final result (`SUCCESS`, `FAILURE`, ...); `None` while running.
    pub result: Option<String>,
    /// Whether the build is still running.
    pub building: bool,
    /// Start timestamp in milliseconds since the Unix epoch.
    pub timestamp_ms: Option<u64>,
    /// Duration in milliseconds, when reported.
    pub duration_ms: Option<u64>,
    /// Human-readable build causes.
    pub causes: Vec<String>,
    /// Commits included in the build.
    pub commits: Vec<BuildCommit>,
    /// Build parameters with secret-like values redacted.
    pub parameters: Vec<BuildParameter>,
}

/// Continuous integration capability.
#[async_trait]
pub trait CiCdProvider: ConnectionProvider {
    /// Lists jobs and folders under `folder` (`None` for the root).
    async fn list_jobs(&self, folder: Option<&str>) -> CoreResult<Vec<JobSummary>>;

    /// Lists the most recent builds of `job_path`, newest first.
    async fn list_builds(&self, job_path: &str, limit: usize) -> CoreResult<Vec<BuildSummary>>;

    /// Triggers a new build of `job_path`.
    async fn trigger_build(&self, job_path: &str) -> CoreResult<TriggerOutcome>;

    /// Returns detailed diagnostics for one build.
    async fn describe_build(&self, _job: &str, _number: u64) -> CoreResult<BuildDetails> {
        Err(CoreError::Unsupported(
            "build details are not supported by this provider",
        ))
    }
}

/// Connection dialog field that can offer live suggestions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileField {
    /// Kubeconfig context names discovered from the profile's kubeconfig file.
    KubeContext,
    /// Databases/catalogs discovered from a reachable server.
    Database,
}

/// Creates [`ConnectionProvider`] instances for one service kind.
#[async_trait]
pub trait ProviderFactory: Send + Sync + 'static {
    /// Service kind this factory handles.
    fn kind(&self) -> ServiceKind;

    /// Whether this factory can connect a specific profile.
    ///
    /// Defaults to a kind comparison; implementations may narrow support further (for example by
    /// auth method or protocol version).
    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == self.kind()
    }

    /// Suggests values for `field` based on `draft`.
    ///
    /// Used by the connection dialog to populate pickers (kube contexts, databases). Defaults to
    /// no suggestions; factories that can discover values override this method.
    fn suggestions(
        &self,
        _field: ProfileField,
        _draft: &ConnectionProfile,
    ) -> CoreResult<Vec<String>> {
        Ok(Vec::new())
    }

    /// Opens a connection for `profile`, resolving secrets through `secrets`.
    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>>;

    /// Builds the isolated shell context for `profile`, optionally scoped to `namespace`.
    fn shell_context(
        &self,
        _profile: &ConnectionProfile,
        _secrets: &dyn SecretStore,
        _namespace: Option<&str>,
    ) -> CoreResult<ShellContext> {
        Err(CoreError::Unsupported(
            "interactive shell is not supported for this service",
        ))
    }
}

/// Registry of provider factories, populated at application startup.
#[derive(Default)]
pub struct ProviderRegistry {
    factories: RwLock<Vec<Arc<dyn ProviderFactory>>>,
}

impl ProviderRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a factory. A previously registered factory for the same service kind is replaced.
    pub fn register(&self, factory: Arc<dyn ProviderFactory>) {
        let mut factories = self
            .factories
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        factories.retain(|existing| existing.kind() != factory.kind());
        factories.push(factory);
    }

    /// Whether a factory is registered for `kind`.
    pub fn supports(&self, kind: ServiceKind) -> bool {
        self.factories
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .any(|factory| factory.kind() == kind)
    }

    /// The factory registered for `kind`, when there is one.
    ///
    /// The connection dialog uses this to discover suggestions (kube contexts, databases) from the
    /// provider that will eventually open the connection.
    pub fn get(&self, kind: ServiceKind) -> Option<Arc<dyn ProviderFactory>> {
        self.factories
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .find(|factory| factory.kind() == kind)
            .cloned()
    }

    /// Creates a connection for `profile` using the matching factory.
    pub async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let factory = {
            let factories = self
                .factories
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            factories
                .iter()
                .find(|factory| factory.supports(profile))
                .cloned()
        };

        let factory = factory.ok_or(CoreError::ProviderUnavailable(profile.kind))?;
        factory.connect(profile, secrets).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{AuthMethod, Environment, SecretKey};
    use crate::secrets::InMemorySecretStore;

    struct MockProvider {
        id: Uuid,
        kind: ServiceKind,
        read_only: bool,
    }

    #[async_trait]
    impl ConnectionProvider for MockProvider {
        fn id(&self) -> Uuid {
            self.id
        }

        fn kind(&self) -> ServiceKind {
            self.kind
        }

        fn read_only(&self) -> bool {
            self.read_only
        }

        async fn test_connection(&self) -> CoreResult<()> {
            Ok(())
        }

        async fn disconnect(&self) -> CoreResult<()> {
            Ok(())
        }

        fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl SqlProvider for MockProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["mock".to_string()])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            Ok(Vec::new())
        }

        async fn describe_table(&self, _table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
            Ok(Vec::new())
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }
    }

    struct MockFactory;

    #[async_trait]
    impl ProviderFactory for MockFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(MockProvider {
                id: profile.id,
                kind: profile.kind,
                read_only: profile.read_only,
            }))
        }
    }

    fn sample_profile(environment: Environment) -> ConnectionProfile {
        ConnectionProfile::new(
            "local",
            ServiceKind::Postgres,
            environment,
            "localhost",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        )
    }

    fn secrets() -> Arc<dyn SecretStore> {
        Arc::new(InMemorySecretStore::new())
    }

    #[tokio::test]
    async fn missing_provider_returns_provider_unavailable() {
        let registry = ProviderRegistry::new();
        let profile = sample_profile(Environment::Dev);

        let err = match registry.connect(&profile, secrets()).await {
            Ok(_) => panic!("connect must fail when no factory is registered"),
            Err(err) => err,
        };
        assert!(matches!(
            err,
            CoreError::ProviderUnavailable(ServiceKind::Postgres)
        ));
    }

    #[tokio::test]
    async fn registered_factory_connects_cleanly() {
        let registry = ProviderRegistry::new();
        assert!(!registry.supports(ServiceKind::Postgres));

        registry.register(Arc::new(MockFactory));
        assert!(registry.supports(ServiceKind::Postgres));
        assert!(!registry.supports(ServiceKind::Redis));
        assert_eq!(
            registry
                .get(ServiceKind::Postgres)
                .map(|factory| factory.kind()),
            Some(ServiceKind::Postgres)
        );
        assert!(registry.get(ServiceKind::Redis).is_none());

        let profile = sample_profile(Environment::Prod);
        let provider = registry.connect(&profile, secrets()).await.unwrap();

        assert_eq!(provider.id(), profile.id);
        assert_eq!(provider.kind(), ServiceKind::Postgres);
        assert!(provider.read_only());
        provider.test_connection().await.unwrap();
        provider.disconnect().await.unwrap();

        let sql = provider.clone().as_sql().expect("sql capability");
        assert_eq!(sql.list_databases().await.unwrap(), vec!["mock"]);
        assert!(provider.clone().as_logs().is_none());
        assert!(provider.clone().as_kv().is_none());
        assert!(provider.clone().as_resources().is_none());
        assert!(provider.clone().as_object().is_none());
        assert!(provider.clone().as_queue().is_none());
        assert!(provider.clone().as_cicd().is_none());
        assert!(provider.as_document().is_none());
    }

    #[test]
    fn sql_provider_default_open_session_returns_none() {
        let provider = Arc::new(MockProvider {
            id: Uuid::new_v4(),
            kind: ServiceKind::Postgres,
            read_only: false,
        });
        let sql = provider.as_sql().expect("sql capability");
        assert!(sql.open_session().is_none());
    }

    #[test]
    fn ensure_writable_rejects_read_only_connections() {
        assert!(ensure_writable(false).is_ok());

        let err = ensure_writable(true).expect_err("read-only connections must reject writes");
        match err {
            CoreError::ReadOnlyViolation(message) => {
                assert_eq!(message, "Connection is read-only");
            }
            other => panic!("expected a read-only violation, got {other:?}"),
        }
        assert!(matches!(
            ensure_writable(true),
            Err(CoreError::ReadOnlyViolation(_))
        ));
    }

    #[test]
    fn kv_ttl_serde_roundtrip() {
        assert_eq!(serde_json::to_string(&KvTtl::Keep).unwrap(), "\"keep\"");
        assert_eq!(
            serde_json::to_string(&KvTtl::Persist).unwrap(),
            "\"persist\""
        );
        assert_eq!(
            serde_json::to_string(&KvTtl::ExpireIn(60)).unwrap(),
            "{\"expire_in\":60}"
        );

        for ttl in [KvTtl::Keep, KvTtl::Persist, KvTtl::ExpireIn(3_600)] {
            let json = serde_json::to_string(&ttl).unwrap();
            let back: KvTtl = serde_json::from_str(&json).unwrap();
            assert_eq!(back, ttl);
        }
    }

    #[test]
    fn kv_database_and_scan_page_roundtrip() {
        let database = KvDatabase {
            index: 2,
            keys: Some(42),
        };
        let json = serde_json::to_string(&database).unwrap();
        let back: KvDatabase = serde_json::from_str(&json).unwrap();
        assert_eq!(back, database);
        assert_eq!(
            KvDatabase {
                index: 0,
                keys: None
            }
            .keys,
            None
        );

        let page = KeyScanPage {
            keys: vec!["user:1".to_string(), "user:2".to_string()],
            cursor: Some("7".to_string()),
        };
        let json = serde_json::to_string(&page).unwrap();
        let back: KeyScanPage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, page);
    }

    #[test]
    fn kv_value_tracks_truncation_and_size() {
        let value = KvValue::new(CellValue::text("hello"), "string");
        assert!(!value.truncated);
        assert_eq!(value.size, None);
        assert_eq!(value.ttl_secs, None);
        assert_eq!(value.type_name, "string");

        let big = KvValue {
            value: CellValue::text("hel"),
            ttl_secs: Some(30),
            type_name: "string".to_string(),
            truncated: true,
            size: Some(10),
            item_count: None,
        };
        assert!(big.truncated);
        assert_eq!(big.size, Some(10));
        assert_eq!(big.item_count, None);
        assert_eq!(value.item_count, None);
    }

    #[test]
    fn build_status_maps_to_status_levels() {
        assert_eq!(BuildStatus::Success.status_level(), StatusLevel::Ok);
        assert_eq!(BuildStatus::Unstable.status_level(), StatusLevel::Warning);
        assert_eq!(BuildStatus::Aborted.status_level(), StatusLevel::Warning);
        assert_eq!(BuildStatus::Failure.status_level(), StatusLevel::Error);
        assert_eq!(
            BuildStatus::Running.status_level(),
            StatusLevel::Progressing
        );
        assert_eq!(BuildStatus::NotBuilt.status_level(), StatusLevel::Unknown);
        assert_eq!(BuildStatus::Disabled.status_level(), StatusLevel::Unknown);
        assert_eq!(BuildStatus::Unknown.status_level(), StatusLevel::Unknown);
    }

    #[test]
    fn build_status_labels_are_human_readable() {
        assert_eq!(BuildStatus::Success.label(), "Success");
        assert_eq!(BuildStatus::Unstable.label(), "Unstable");
        assert_eq!(BuildStatus::Failure.label(), "Failure");
        assert_eq!(BuildStatus::Aborted.label(), "Aborted");
        assert_eq!(BuildStatus::NotBuilt.label(), "Not Built");
        assert_eq!(BuildStatus::Running.label(), "Running");
        assert_eq!(BuildStatus::Disabled.label(), "Disabled");
        assert_eq!(BuildStatus::Unknown.label(), "Unknown");
    }

    #[test]
    fn phase2_transfer_types_serde_roundtrip() {
        let job = JobSummary {
            name: "deploy".to_string(),
            full_name: "team/deploy".to_string(),
            is_folder: false,
            status: BuildStatus::Success,
            last_build: Some(7),
        };
        let json = serde_json::to_string(&job).unwrap();
        assert_eq!(serde_json::from_str::<JobSummary>(&json).unwrap(), job);

        let build = BuildSummary {
            number: 7,
            status: BuildStatus::Running,
            building: true,
            timestamp_ms: Some(1_700_000_000_000),
            duration_ms: None,
            display_name: Some("#7".to_string()),
        };
        let json = serde_json::to_string(&build).unwrap();
        assert_eq!(serde_json::from_str::<BuildSummary>(&json).unwrap(), build);

        let trigger = TriggerOutcome {
            queue_url: Some("queue/item/1".to_string()),
        };
        let json = serde_json::to_string(&trigger).unwrap();
        assert_eq!(
            serde_json::from_str::<TriggerOutcome>(&json).unwrap(),
            trigger
        );

        let queue = QueueInfo {
            name: "jobs".to_string(),
            vhost: "/".to_string(),
            state: "running".to_string(),
            durable: true,
            messages_ready: 3,
            messages_unacked: 1,
            consumers: 2,
            publish_rate: Some(1.5),
            deliver_rate: None,
            queue_type: Some("quorum".to_string()),
        };
        assert!(queue.is_quorum());
        let json = serde_json::to_string(&queue).unwrap();
        let back: QueueInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back, queue);
        assert!(back.is_quorum());

        let legacy: QueueInfo = serde_json::from_str(
            r#"{"name":"q","vhost":"/","state":"running","durable":true,"messages_ready":0,"messages_unacked":0,"consumers":0,"publish_rate":null,"deliver_rate":null}"#,
        )
        .unwrap();
        assert_eq!(legacy.queue_type, None);
        assert!(!legacy.is_quorum());

        let exchange = ExchangeInfo {
            name: "amq.direct".to_string(),
            vhost: "/".to_string(),
            kind: "direct".to_string(),
            durable: true,
            internal: false,
        };
        let json = serde_json::to_string(&exchange).unwrap();
        assert_eq!(
            serde_json::from_str::<ExchangeInfo>(&json).unwrap(),
            exchange
        );

        let message = PeekedMessage {
            payload: "{}".to_string(),
            payload_encoding: "string".to_string(),
            exchange: "amq.direct".to_string(),
            routing_key: "jobs".to_string(),
            redelivered: false,
            properties: vec![("content_type".to_string(), "application/json".to_string())],
        };
        let json = serde_json::to_string(&message).unwrap();
        assert_eq!(
            serde_json::from_str::<PeekedMessage>(&json).unwrap(),
            message
        );

        let request = PublishRequest {
            routing_key: "jobs".to_string(),
            payload: "{}".to_string(),
            headers: vec![("trace".to_string(), "abc".to_string())],
            content_type: Some("application/json".to_string()),
        };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(
            serde_json::from_str::<PublishRequest>(&json).unwrap(),
            request
        );

        let outcome = PublishOutcome { routed: true };
        let json = serde_json::to_string(&outcome).unwrap();
        assert_eq!(
            serde_json::from_str::<PublishOutcome>(&json).unwrap(),
            outcome
        );

        let data = ObjectData {
            bytes: vec![1, 2, 3],
            content_type: Some("application/octet-stream".to_string()),
            size: 3,
            truncated: false,
        };
        let json = serde_json::to_string(&data).unwrap();
        assert_eq!(serde_json::from_str::<ObjectData>(&json).unwrap(), data);
    }

    #[test]
    fn cell_value_display() {
        assert_eq!(CellValue::Null.to_string(), "NULL");
        assert_eq!(CellValue::Bool(true).to_string(), "true");
        assert_eq!(CellValue::Int(-7).to_string(), "-7");
        assert_eq!(CellValue::Float(1.5).to_string(), "1.5");
        assert_eq!(CellValue::text("hello").to_string(), "hello");
        assert_eq!(
            CellValue::Bytes(Arc::from(&[1u8, 2, 3][..])).to_string(),
            "<3 bytes>"
        );
        assert!(CellValue::Null.is_null());
        assert_eq!(CellValue::other("x"), CellValue::Other(Arc::from("x")));
    }

    #[test]
    fn query_request_builder_sets_options() {
        let token = CancellationToken::new();
        let request = QueryRequest::new("SELECT 1")
            .with_params(vec![CellValue::Int(1)])
            .with_max_rows(10)
            .with_timeout(Duration::from_secs(5))
            .with_cancel(token.clone());

        assert_eq!(request.sql, "SELECT 1");
        assert_eq!(request.params, vec![CellValue::Int(1)]);
        assert_eq!(request.max_rows, Some(10));
        assert_eq!(request.timeout, Some(Duration::from_secs(5)));
        assert!(request.cancel.is_some());
        assert!(!request.read_only);
    }

    #[test]
    fn query_request_read_only_combines_with_provider_flag() {
        assert!(!QueryRequest::new("SELECT 1").effective_read_only(false));
        assert!(QueryRequest::new("SELECT 1").effective_read_only(true));
        assert!(
            QueryRequest::new("SELECT 1")
                .with_read_only(true)
                .effective_read_only(false)
        );
        assert!(
            QueryRequest::new("SELECT 1")
                .with_read_only(true)
                .effective_read_only(true)
        );
    }

    #[test]
    fn tabular_result_row_count() {
        let result = TabularResult::new(
            vec![ColumnMeta::new("id")],
            vec![vec![CellValue::Int(1)], vec![CellValue::Int(2)]],
        );
        assert_eq!(result.row_count(), 2);
        assert_eq!(TabularResult::empty().row_count(), 0);
    }

    #[test]
    fn log_target_builder() {
        let target = LogTarget::new("api-0")
            .with_namespace("prod")
            .with_container("api");
        assert_eq!(target.kind, None);
        assert_eq!(target.namespace.as_deref(), Some("prod"));
        assert_eq!(target.name, "api-0");
        assert_eq!(target.container.as_deref(), Some("api"));

        let typed = LogTarget::new("api-0").with_kind(ResourceKind::Pod);
        assert_eq!(typed.kind, Some(ResourceKind::Pod));

        let line = LogLine::new("ready");
        assert_eq!(line.message, "ready");
        assert!(!line.is_stderr);
    }

    #[test]
    fn log_request_previous_defaults_to_false_and_has_builder() {
        let target = LogTarget::new("api-0").with_namespace("prod");
        let request = LogRequest::new(target.clone(), true, Some(200), CancellationToken::new());

        assert_eq!(request.target, target);
        assert!(request.follow);
        assert_eq!(request.tail_lines, Some(200));
        assert!(!request.previous);

        let previous = request.with_previous(true);
        assert!(previous.previous);
        assert!(!previous.with_previous(false).previous);
    }

    #[test]
    fn diagnostic_detail_types_serde_roundtrip() {
        let queue = QueueDetails {
            vhost: "/".to_string(),
            name: "jobs".to_string(),
            queue_type: Some("quorum".to_string()),
            state: Some("running".to_string()),
            messages_ready: 3,
            messages_unacked: 1,
            publish_rate: Some(1.5),
            deliver_rate: Some(2.0),
            ack_rate: Some(0.5),
            policy: Some("ha-all".to_string()),
            dead_letter_exchange: Some("dlx".to_string()),
            dead_letter_routing_key: Some("jobs.dead".to_string()),
            consumers: vec![QueueConsumerInfo {
                tag: "c1".to_string(),
                channel_name: "channel-1".to_string(),
                peer_host: Some("10.0.0.5".to_string()),
                prefetch_count: Some(20),
                ack_required: true,
            }],
            bindings: vec![QueueBindingInfo {
                source: "amq.direct".to_string(),
                routing_key: "jobs".to_string(),
            }],
        };
        let json = serde_json::to_string(&queue).unwrap();
        assert_eq!(serde_json::from_str::<QueueDetails>(&json).unwrap(), queue);

        let build = BuildDetails {
            job: "team/deploy".to_string(),
            number: 42,
            result: Some("FAILURE".to_string()),
            building: false,
            timestamp_ms: Some(1_700_000_000_000),
            duration_ms: Some(2_500),
            causes: vec!["Started by user alice".to_string()],
            commits: vec![BuildCommit {
                id: "abc123".to_string(),
                author: "Alice".to_string(),
                message: "Fix retry loop".to_string(),
            }],
            parameters: vec![BuildParameter {
                name: "DB_PASSWORD".to_string(),
                value: "[REDACTED]".to_string(),
            }],
        };
        let json = serde_json::to_string(&build).unwrap();
        assert_eq!(serde_json::from_str::<BuildDetails>(&json).unwrap(), build);
    }

    #[test]
    fn sql_provider_default_preview_is_postgres_style() {
        let provider = MockProvider {
            id: Uuid::new_v4(),
            kind: ServiceKind::Postgres,
            read_only: true,
        };
        let table = TableRef {
            schema: Some("public".to_string()),
            name: "users".to_string(),
            kind: "table".to_string(),
            row_estimate: None,
        };
        assert_eq!(
            provider.preview_sql(&table, 100),
            "SELECT * FROM \"public\".\"users\" LIMIT 100"
        );

        let unqualified = TableRef::new("users");
        assert_eq!(
            provider.preview_sql(&unqualified, 10),
            "SELECT * FROM \"users\" LIMIT 10"
        );
    }

    #[tokio::test]
    async fn sql_provider_default_explain_is_unsupported() {
        let provider = MockProvider {
            id: Uuid::new_v4(),
            kind: ServiceKind::Postgres,
            read_only: true,
        };
        let request = ExplainRequest::new("SELECT 1", crate::plan::ExplainMode::Estimated);
        let err = provider.explain(request).await.unwrap_err();
        assert!(matches!(err, CoreError::Unsupported(_)));
        assert!(
            err.to_string()
                .contains("execution plans are not supported")
        );
    }

    #[tokio::test]
    async fn sql_provider_default_object_and_diagram_methods_are_unsupported() {
        let provider = MockProvider {
            id: Uuid::new_v4(),
            kind: ServiceKind::Postgres,
            read_only: true,
        };

        let err = provider.describe_object("public.users").await.unwrap_err();
        assert!(matches!(err, CoreError::Unsupported(_)));
        assert!(
            err.to_string()
                .contains("object inspection is not supported")
        );

        let err = provider
            .load_diagram(crate::diagram::DiagramScope::Database)
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::Unsupported(_)));
        assert!(err.to_string().contains("ER diagrams are not supported"));
    }

    #[test]
    fn provider_factory_default_suggestions_are_empty() {
        let factory = MockFactory;
        let profile = sample_profile(Environment::Dev);
        assert!(
            factory
                .suggestions(ProfileField::Database, &profile)
                .unwrap()
                .is_empty()
        );
        assert!(
            factory
                .suggestions(ProfileField::KubeContext, &profile)
                .unwrap()
                .is_empty()
        );
    }
}
