//! Pure data model for the unified object explorer.
//!
//! The module owns the stable node identifiers, the node payloads, and the flattening rules that
//! turn the profile list plus the lazily loaded [`Catalog`] into the flat row list the view
//! virtualises. Nothing here touches GPUI, so every rule can be unit-tested without a window.

use std::collections::HashSet;
use std::mem;
use std::ops::Range;

use kestrel_core::{
    AdminObject, AdminObjectKind, ConnectionColor, ConnectionProfile, Environment, ForeignKey,
    ObjectColumn, ObjectDetails, ObjectIndex, ResourceKind, ResourceSummary, RoutineRef,
    SequenceRef, ServiceKind, StatusLevel, TableRef, TriggerInfo,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::connections::{
    Catalog, CatalogScope, ConnectionStatus, Loadable, TableKey, resolved_primary_database,
};
use crate::env_style;

/// Schema assumed when a relation does not report one.
pub const DEFAULT_SCHEMA: &str = "public";

/// How the object explorer groups saved connections.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExplorerGrouping {
    /// Connections grouped under `Production` / `Test` / `Development`.
    #[default]
    ByEnvironment,
    /// Connections grouped by environment, then by service kind.
    ByEnvAndKind,
    /// Connections grouped by service kind at the root.
    ByKind,
}

impl ExplorerGrouping {
    /// Short label used by the grouping toggle tooltip.
    pub fn label(&self) -> &'static str {
        match self {
            Self::ByEnvironment => "Environment",
            Self::ByEnvAndKind => "Env › Type",
            Self::ByKind => "Service Type",
        }
    }

    /// Next grouping mode in toggle order.
    pub fn next(self) -> Self {
        match self {
            Self::ByEnvironment => Self::ByEnvAndKind,
            Self::ByEnvAndKind => Self::ByKind,
            Self::ByKind => Self::ByEnvironment,
        }
    }
}

/// Stable identifier of one node in the explorer tree.
///
/// Ids are derived from names and connection ids only, never from catalog load state, so an
/// expanded node keeps its identity across refreshes, reconnects and filter changes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NodeId(pub String);

impl NodeId {
    /// Id of the collapsible header of `environment`.
    pub fn env_group(environment: Environment) -> Self {
        Self(format!("env:{}", environment_segment(environment)))
    }

    /// Id of the collapsible service-kind header, optionally scoped below `environment`.
    pub fn kind_group(environment: Option<Environment>, kind: ServiceKind) -> Self {
        let kind = service_kind_segment(kind);
        match environment {
            Some(environment) => Self(format!(
                "env:{}/kind:{kind}",
                environment_segment(environment)
            )),
            None => Self(format!("kind:{kind}")),
        }
    }

    /// Id of the root node of `connection_id`.
    pub fn connection(connection_id: Uuid) -> Self {
        Self(format!("conn:{connection_id}"))
    }

    /// Id of the `Databases` folder below `connection_id`.
    pub fn databases(connection_id: Uuid) -> Self {
        Self(format!("conn:{connection_id}/dbs"))
    }

    /// Id of one database node.
    pub fn database(connection_id: Uuid, database: &str) -> Self {
        Self(format!("conn:{connection_id}/db:{database}"))
    }

    /// Id of one schema node.
    pub fn schema(connection_id: Uuid, database: &str, schema: &str) -> Self {
        Self(format!(
            "conn:{connection_id}/db:{database}/schema:{schema}"
        ))
    }

    /// Id of the `Tables` folder of one database/schema pair.
    ///
    /// An empty `schema` is the schema-less form: providers that never report a schema keep
    /// their `Tables` and `Views` folders directly below the database node.
    pub fn tables_folder(connection_id: Uuid, database: &str, schema: &str) -> Self {
        Self(format!(
            "{}/tables",
            scoped(connection_id, database, schema)
        ))
    }

    /// Id of the `Views` folder of one database/schema pair.
    pub fn views_folder(connection_id: Uuid, database: &str, schema: &str) -> Self {
        Self(format!("{}/views", scoped(connection_id, database, schema)))
    }

    /// Id of the `Routines` folder of one database/schema pair.
    pub fn routines_folder(connection_id: Uuid, database: &str, schema: &str) -> Self {
        Self(format!(
            "{}/routines",
            scoped(connection_id, database, schema)
        ))
    }

    /// Id of one routine node.
    pub fn routine(
        connection_id: Uuid,
        database: &str,
        schema: &str,
        routine: &RoutineRef,
    ) -> Self {
        let arguments = routine.arguments.as_deref().unwrap_or("");
        Self(format!(
            "{}/r:{}({})",
            scoped(connection_id, database, schema),
            routine.name,
            arguments
        ))
    }

    /// Id of the `Sequences` folder of one database/schema pair.
    pub fn sequences_folder(connection_id: Uuid, database: &str, schema: &str) -> Self {
        Self(format!("{}/seqs", scoped(connection_id, database, schema)))
    }

    /// Id of one sequence node.
    pub fn sequence(
        connection_id: Uuid,
        database: &str,
        schema: &str,
        sequence: &SequenceRef,
    ) -> Self {
        Self(format!(
            "{}/s:{}",
            scoped(connection_id, database, schema),
            sequence.name
        ))
    }

    /// Id of one table or view node.
    pub fn relation(connection_id: Uuid, database: &str, schema: &str, table: &str) -> Self {
        Self(format!(
            "{}/t:{table}",
            scoped(connection_id, database, schema)
        ))
    }

    /// Id of the `Columns` folder of one relation.
    pub fn columns_folder(connection_id: Uuid, database: &str, schema: &str, table: &str) -> Self {
        Self(format!(
            "{}/t:{table}/cols",
            scoped(connection_id, database, schema)
        ))
    }

    /// Id of one column node.
    pub fn column(
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Self {
        Self(format!(
            "{}/t:{table}/col:{column}",
            scoped(connection_id, database, schema)
        ))
    }

    /// Id of one table group (`Indexes`, `Foreign Keys`, `Triggers`).
    pub fn table_group(
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &str,
        group: TableGroupKind,
    ) -> Self {
        Self(format!(
            "{}/t:{table}/{}",
            scoped(connection_id, database, schema),
            group.segment()
        ))
    }

    /// Id of one index node.
    pub fn index(
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &str,
        index: &str,
    ) -> Self {
        Self(format!(
            "{}/t:{table}/idx:{index}",
            scoped(connection_id, database, schema)
        ))
    }

    /// Id of one foreign key node.
    pub fn foreign_key(
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &str,
        foreign_key: &str,
    ) -> Self {
        Self(format!(
            "{}/t:{table}/fk:{foreign_key}",
            scoped(connection_id, database, schema)
        ))
    }

    /// Id of one trigger node.
    pub fn trigger(
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &str,
        trigger: &str,
    ) -> Self {
        Self(format!(
            "{}/t:{table}/trg:{trigger}",
            scoped(connection_id, database, schema)
        ))
    }

    /// Id of the `Namespaces` folder below `connection_id`.
    pub fn namespaces(connection_id: Uuid) -> Self {
        Self(format!("conn:{connection_id}/ns"))
    }

    /// Id of one namespace node.
    pub fn namespace(connection_id: Uuid, namespace: &str) -> Self {
        Self(format!("conn:{connection_id}/ns:{namespace}"))
    }

    /// Id of one resource folder (`Pods`, `Deployments`, `Services`) inside a namespace.
    pub fn resource_folder(connection_id: Uuid, namespace: &str, kind: &ResourceKind) -> Self {
        Self(format!(
            "conn:{connection_id}/ns:{namespace}/k:{}",
            resource_kind_segment(kind)
        ))
    }

    /// Id of one resource row inside a namespace/kind folder.
    pub fn resource(connection_id: Uuid, namespace: &str, kind: &ResourceKind, name: &str) -> Self {
        Self(format!(
            "conn:{connection_id}/ns:{namespace}/k:{}/{name}",
            resource_kind_segment(kind)
        ))
    }

    /// Id of one leaf resource listed at the provider root (Redis database, RabbitMQ vhost, ...).
    pub fn root_resource(connection_id: Uuid, kind: &ResourceKind, name: &str) -> Self {
        Self(format!(
            "conn:{connection_id}/root:{}/{name}",
            resource_kind_segment(kind)
        ))
    }

    /// Whether this id identifies a leaf resource listed at the provider root.
    pub fn is_root_resource(&self) -> bool {
        self.0.contains("/root:")
    }

    /// Id of the `Server Objects` folder below `connection_id`.
    pub fn server_objects_folder(connection_id: Uuid) -> Self {
        Self(format!("conn:{connection_id}/srv"))
    }

    /// Id of the `Server Objects` folder below `connection_id`.
    pub fn server_objects(connection_id: Uuid) -> Self {
        Self::server_objects_folder(connection_id)
    }

    /// Id of one administration object folder, at server or database scope.
    pub fn admin_folder(
        connection_id: Uuid,
        database: Option<&str>,
        kind: AdminObjectKind,
    ) -> Self {
        let segment = admin_kind_segment(kind);
        match database {
            Some(database) => Self(format!(
                "conn:{connection_id}/db:{database}/admin/{segment}"
            )),
            None => Self(format!("conn:{connection_id}/srv/{segment}")),
        }
    }

    /// Id of one administration object row.
    pub fn admin_object(
        connection_id: Uuid,
        database: Option<&str>,
        kind: AdminObjectKind,
        name: &str,
    ) -> Self {
        let parent = Self::admin_folder(connection_id, database, kind);
        Self(format!("{}/o:{name}", parent.0))
    }

    /// Id of the inline error row of `suffix` below `connection_id`.
    pub fn inline_error(connection_id: Uuid, suffix: &str) -> Self {
        Self(format!("conn:{connection_id}/err:{suffix}"))
    }

    /// Id of the inline loading row of `suffix` below `connection_id`.
    pub fn inline_loading(connection_id: Uuid, suffix: &str) -> Self {
        Self(format!("conn:{connection_id}/loading:{suffix}"))
    }

    /// The database this node identifies, when the node is a database row.
    ///
    /// Schema and relation nodes below a database are not database rows themselves.
    pub fn database_target(&self) -> Option<(Uuid, &str)> {
        let rest = self.0.strip_prefix("conn:")?;
        let (connection, path) = rest.split_once('/')?;
        let connection_id = Uuid::parse_str(connection).ok()?;
        let database = path.strip_prefix("db:")?;
        (!database.is_empty() && !database.contains('/')).then_some((connection_id, database))
    }

    /// The connection this id belongs to, when it is below one.
    pub fn connection_id(&self) -> Option<Uuid> {
        let rest = self.0.strip_prefix("conn:")?;
        let (connection, _) = rest.split_once('/').unwrap_or((rest, ""));
        Uuid::parse_str(connection).ok()
    }
}

/// Stable id segment for one environment.
fn environment_segment(environment: Environment) -> &'static str {
    match environment {
        Environment::Prod => "prod",
        Environment::Test => "test",
        Environment::Dev => "dev",
    }
}

/// Stable id segment for one administration object kind.
fn admin_kind_segment(kind: AdminObjectKind) -> &'static str {
    match kind {
        AdminObjectKind::Roles => "roles",
        AdminObjectKind::Tablespaces => "tablespaces",
        AdminObjectKind::ServerPrincipals => "server_principals",
        AdminObjectKind::LinkedServers => "linked_servers",
        AdminObjectKind::DatabasePrincipals => "database_principals",
    }
}

/// Stable id segment for one service kind.
fn service_kind_segment(kind: ServiceKind) -> &'static str {
    match kind {
        ServiceKind::Postgres => "postgres",
        ServiceKind::Mssql => "mssql",
        ServiceKind::MySql => "mysql",
        ServiceKind::Kubernetes => "kubernetes",
        ServiceKind::Redis => "redis",
        ServiceKind::Kafka => "kafka",
        ServiceKind::RabbitMq => "rabbitmq",
        ServiceKind::Minio => "minio",
        ServiceKind::Jenkins => "jenkins",
        ServiceKind::MongoDb => "mongodb",
        ServiceKind::Elasticsearch => "elasticsearch",
    }
}

/// Root resource kind exposed by a provider kind before its catalog has loaded.
fn root_kind_for_service(kind: ServiceKind) -> ResourceKind {
    match kind {
        ServiceKind::Kubernetes => ResourceKind::Namespace,
        ServiceKind::Redis => ResourceKind::Other("Database".to_string()),
        ServiceKind::Kafka => ResourceKind::Other("Topic".into()),
        ServiceKind::RabbitMq => ResourceKind::Other("VHost".to_string()),
        ServiceKind::Minio => ResourceKind::Other("Bucket".to_string()),
        ServiceKind::Jenkins => ResourceKind::Other("Job".to_string()),
        ServiceKind::Postgres
        | ServiceKind::Mssql
        | ServiceKind::MySql
        | ServiceKind::MongoDb
        | ServiceKind::Elasticsearch => ResourceKind::Other("Resource".to_string()),
    }
}

/// Plural folder title of one root resource kind.
///
/// `ResourceKind::Other` carries a provider-defined singular label, so the known resource labels
/// are pluralized here while unknown labels keep their stored form.
fn root_resource_label(kind: &ResourceKind) -> String {
    match kind {
        ResourceKind::Namespace => "Namespaces".to_string(),
        ResourceKind::Pod => "Pods".to_string(),
        ResourceKind::Deployment => "Deployments".to_string(),
        ResourceKind::Service => "Services".to_string(),
        ResourceKind::Other(label) => match label.as_str() {
            "Database" => "Databases".to_string(),
            "VHost" => "VHosts".to_string(),
            "Bucket" => "Buckets".to_string(),
            "Job" => "Jobs".to_string(),
            other if other.ends_with('s') => other.to_string(),
            other => format!("{other}s"),
        },
        _ => "Resources".to_string(),
    }
}

/// Prefix shared by every node below one database/schema pair.
fn scoped(connection_id: Uuid, database: &str, schema: &str) -> String {
    if schema.is_empty() {
        format!("conn:{connection_id}/db:{database}")
    } else {
        format!("conn:{connection_id}/db:{database}/schema:{schema}")
    }
}

/// Stable id segment for one resource kind.
fn resource_kind_segment(kind: &ResourceKind) -> String {
    match kind {
        ResourceKind::Namespace => "namespace".to_string(),
        ResourceKind::Pod => "pod".to_string(),
        ResourceKind::Deployment => "deployment".to_string(),
        ResourceKind::Service => "service".to_string(),
        ResourceKind::Other(label) => format!("other:{label}"),
        _ => "other".to_string(),
    }
}

/// Kinds shown below a Kubernetes namespace, in display order.
pub const RESOURCE_CHILD_KINDS: [ResourceKind; 3] = [
    ResourceKind::Pod,
    ResourceKind::Deployment,
    ResourceKind::Service,
];

/// The collapsible metadata groups shown below an expanded relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TableGroupKind {
    /// Indexes defined on the relation.
    Indexes,
    /// Foreign keys declared on the relation.
    ForeignKeys,
    /// Triggers defined on the relation.
    Triggers,
}

impl TableGroupKind {
    /// Folder label shown on the row.
    pub fn label(self) -> &'static str {
        match self {
            Self::Indexes => "Indexes",
            Self::ForeignKeys => "Foreign Keys",
            Self::Triggers => "Triggers",
        }
    }

    /// Stable node id path segment.
    fn segment(self) -> &'static str {
        match self {
            Self::Indexes => "idx",
            Self::ForeignKeys => "fks",
            Self::Triggers => "trgs",
        }
    }
}

/// Payload of one explorer row.
///
/// The variants mirror the SQL object hierarchy (environment, connection, database, schema,
/// relation, column) plus two inline status rows and one escape hatch for future non-SQL
/// providers (Kubernetes, Redis, RabbitMQ, MinIO, Jenkins).
#[derive(Debug, Clone, PartialEq)]
pub enum NodeKind {
    /// Collapsible `PROD`/`TEST`/`DEV` header.
    EnvGroup {
        /// Environment the group stands for.
        environment: Environment,
        /// Number of connections in the group.
        count: usize,
    },
    /// Collapsible service-kind header, at the root or below an environment group.
    KindGroup {
        /// Environment the group belongs to; `None` for the flat service-kind grouping.
        environment: Option<Environment>,
        /// Service kind the group stands for.
        kind: ServiceKind,
        /// Number of connections in the group.
        count: usize,
    },
    /// One saved connection.
    Connection {
        /// Profile snapshot the row renders.
        profile: ConnectionProfile,
        /// Live status of the primary session.
        status: ConnectionStatus,
        /// Whether any session of the connection, primary or a secondary database, is not idle.
        has_live_session: bool,
    },
    /// The `Databases` folder of a ready connection.
    DatabasesFolder {
        /// Connection the folder belongs to.
        connection_id: Uuid,
        /// Number of databases visible after applying the connection's visibility filter.
        visible: Option<usize>,
        /// Number of databases listed by the server, before filtering.
        total: Option<usize>,
    },
    /// One database of a connection.
    Database {
        /// Connection the database belongs to.
        connection_id: Uuid,
        /// Database name.
        name: String,
        /// Whether this is the database the connection opens on.
        ///
        /// Every database expands: the others open their own lazy session when they are expanded
        /// and are only distinguished by a slightly stronger label.
        is_default: bool,
    },
    /// One schema (namespace) of a database.
    Schema {
        /// Connection the schema belongs to.
        connection_id: Uuid,
        /// Database the schema belongs to.
        database: String,
        /// Schema name.
        name: String,
    },
    /// The `Tables` folder of one database/schema pair.
    TablesFolder {
        /// Connection the folder belongs to.
        connection_id: Uuid,
        /// Database the folder belongs to.
        database: String,
        /// Schema of the folder; empty for schema-less providers.
        schema: String,
        /// Number of tables in the folder.
        count: usize,
    },
    /// The `Views` folder of one database/schema pair.
    ViewsFolder {
        /// Connection the folder belongs to.
        connection_id: Uuid,
        /// Database the folder belongs to.
        database: String,
        /// Schema of the folder; empty for schema-less providers.
        schema: String,
        /// Number of views in the folder.
        count: usize,
    },
    /// One table or view.
    Relation {
        /// Connection the relation belongs to.
        connection_id: Uuid,
        /// Database the relation belongs to.
        database: String,
        /// Relation metadata.
        table: TableRef,
        /// Whether the relation is a view rather than a table.
        is_view: bool,
    },
    /// The `Routines` folder of one database/schema pair.
    RoutinesFolder {
        /// Connection the folder belongs to.
        connection_id: Uuid,
        /// Database the folder belongs to.
        database: String,
        /// Schema of the folder; empty for schema-less providers.
        schema: String,
        /// Number of routines in the folder, when loaded.
        count: Option<usize>,
    },
    /// One function or stored procedure.
    Routine {
        /// Connection the routine belongs to.
        connection_id: Uuid,
        /// Database the routine belongs to.
        database: String,
        /// Routine metadata.
        routine: RoutineRef,
    },
    /// The `Sequences` folder of one database/schema pair.
    SequencesFolder {
        /// Connection the folder belongs to.
        connection_id: Uuid,
        /// Database the folder belongs to.
        database: String,
        /// Schema of the folder; empty for schema-less providers.
        schema: String,
        /// Number of sequences in the folder, when loaded.
        count: Option<usize>,
    },
    /// One sequence.
    Sequence {
        /// Connection the sequence belongs to.
        connection_id: Uuid,
        /// Database the sequence belongs to.
        database: String,
        /// Sequence metadata.
        sequence: SequenceRef,
    },
    /// One collapsible table metadata group (`Indexes`, `Foreign Keys`, `Triggers`).
    TableGroup {
        /// Connection the table belongs to.
        connection_id: Uuid,
        /// Database the table belongs to.
        database: String,
        /// Table the group belongs to.
        table: TableRef,
        /// Group kind.
        group: TableGroupKind,
        /// Number of entries in the group.
        count: usize,
    },
    /// One index of a relation.
    Index {
        /// Connection the index belongs to.
        connection_id: Uuid,
        /// Database the index belongs to.
        database: String,
        /// Index metadata.
        index: ObjectIndex,
    },
    /// One foreign key declared on a relation.
    ForeignKey {
        /// Connection the foreign key belongs to.
        connection_id: Uuid,
        /// Database the foreign key belongs to.
        database: String,
        /// Foreign key metadata.
        foreign_key: ForeignKey,
    },
    /// One trigger declared on a relation.
    Trigger {
        /// Connection the trigger belongs to.
        connection_id: Uuid,
        /// Database the trigger belongs to.
        database: String,
        /// Trigger metadata.
        trigger: TriggerInfo,
    },
    /// The `Columns` folder of one relation.
    ColumnsFolder {
        /// Connection the relation belongs to.
        connection_id: Uuid,
        /// Database the relation belongs to.
        database: String,
        /// Relation the folder belongs to.
        table: TableRef,
        /// Number of loaded columns, when known.
        count: Option<usize>,
    },
    /// One column of a relation.
    Column {
        /// Connection the column belongs to.
        connection_id: Uuid,
        /// Column name.
        name: String,
        /// Server type name, when known.
        type_name: Option<String>,
        /// Nullability, when known.
        nullable: Option<bool>,
        /// Whether the column participates in the primary key.
        is_pk: bool,
        /// Whether the column participates in a foreign key of the relation.
        is_fk: bool,
    },
    /// The root resource folder of a resource-backed connection.
    ///
    /// Kubernetes exposes `Namespaces`; Redis/RabbitMQ/MinIO/Jenkins expose `Databases`/`VHosts`/
    /// `Buckets`/`Jobs`. Non-Namespace root items render as leaf [`NodeKind::Resource`] rows.
    NamespacesFolder {
        /// Connection the folder belongs to.
        connection_id: Uuid,
        /// Root resource kind the folder lists.
        kind: ResourceKind,
        /// Plural folder label derived from the root kind.
        label: String,
        /// Number of listed root items, once loaded.
        count: Option<usize>,
    },
    /// One Kubernetes namespace.
    Namespace {
        /// Connection the namespace belongs to.
        connection_id: Uuid,
        /// Namespace name.
        name: String,
        /// Whether this is the profile's default namespace.
        is_default: bool,
    },
    /// The `Pods`/`Deployments`/`Services` folder of one namespace.
    ResourceFolder {
        /// Connection the folder belongs to.
        connection_id: Uuid,
        /// Namespace the folder belongs to.
        namespace: String,
        /// Kind listed by the folder.
        kind: ResourceKind,
        /// Number of listed resources, once loaded.
        count: Option<usize>,
    },
    /// One Kubernetes resource.
    Resource {
        /// Connection the resource belongs to.
        connection_id: Uuid,
        /// Summary rendered by the row.
        summary: ResourceSummary,
    },
    /// The `Server Objects` folder of a ready connection that has server-level admin kinds.
    ServerObjectsFolder {
        /// Connection the folder belongs to.
        connection_id: Uuid,
    },
    /// One administration object folder (`Roles`, `Tablespaces`, ...).
    AdminFolder {
        /// Connection the folder belongs to.
        connection_id: Uuid,
        /// Database the folder belongs to; `None` for server-level folders.
        database: Option<String>,
        /// Kind of the administration objects listed by the folder.
        kind: AdminObjectKind,
        /// Number of listed objects, once loaded.
        count: Option<usize>,
        /// Whether the server hid some objects from the current login.
        partial: bool,
    },
    /// One administration object (role, tablespace, principal or linked server).
    AdminObject {
        /// Connection the object belongs to.
        connection_id: Uuid,
        /// Database the object belongs to; `None` for server-level objects.
        database: Option<String>,
        /// Kind of the administration object.
        kind: AdminObjectKind,
        /// Object payload.
        object: AdminObject,
    },
    /// Inline error with a retry command.
    InlineError {
        /// Connection the error belongs to.
        connection_id: Uuid,
        /// Failure message.
        message: String,
        /// Scope a retry refreshes.
        retry_scope: CatalogScope,
    },
    /// Inline loading placeholder.
    InlineLoading {
        /// Text shown next to the spinner.
        label: String,
    },
    /// Reserved extension point for future non-SQL providers.
    Generic {
        /// Stable provider-specific path.
        path: String,
        /// Text shown on the row.
        label: String,
        /// Whether the node is a leaf.
        leaf: bool,
    },
}

impl NodeKind {
    /// Text the filter matches and the row renders.
    ///
    /// Inline status rows have no label: they are only shown below a parent that is already
    /// visible.
    pub fn label(&self) -> Option<&str> {
        match self {
            Self::EnvGroup { environment, .. } => Some(env_style::display_name(*environment)),
            Self::KindGroup { kind, .. } => Some(kind.label()),
            Self::Connection { profile, .. } => Some(&profile.name),
            Self::DatabasesFolder { .. } => Some("Databases"),
            Self::Database { name, .. } => Some(name),
            Self::Schema { name, .. } => Some(name),
            Self::TablesFolder { .. } => Some("Tables"),
            Self::ViewsFolder { .. } => Some("Views"),
            Self::RoutinesFolder { .. } => Some("Routines"),
            Self::Routine { routine, .. } => Some(&routine.name),
            Self::SequencesFolder { .. } => Some("Sequences"),
            Self::Sequence { sequence, .. } => Some(&sequence.name),
            Self::Relation { table, .. } => Some(&table.name),
            Self::TableGroup { group, .. } => Some(group.label()),
            Self::Index { index, .. } => Some(&index.name),
            Self::ForeignKey { foreign_key, .. } => Some(&foreign_key.name),
            Self::Trigger { trigger, .. } => Some(&trigger.name),
            Self::ColumnsFolder { .. } => Some("Columns"),
            Self::Column { name, .. } => Some(name),
            Self::NamespacesFolder { label, .. } => Some(label),
            Self::Namespace { name, .. } => Some(name),
            Self::ResourceFolder { kind, .. } => Some(kind.plural_label()),
            Self::Resource { summary, .. } => Some(&summary.reference.name),
            Self::ServerObjectsFolder { .. } => Some("Server Objects"),
            Self::AdminFolder { kind, .. } => Some(kind.label()),
            Self::AdminObject { object, .. } => Some(object.name()),
            Self::InlineError { .. } | Self::InlineLoading { .. } => None,
            Self::Generic { label, .. } => Some(label),
        }
    }

    /// Label the filter matches, or `None` when the row is never a filter hit.
    ///
    /// Folder labels such as `Columns`, `Indexes`, `Routines` or `Sequences` are deliberately
    /// excluded so typing `index`, `routine` or `seq` keeps matching the actual child rows
    /// instead of revealing every folder with loaded details.
    pub fn filter_label(&self) -> Option<String> {
        match self {
            Self::ColumnsFolder { .. }
            | Self::TableGroup { .. }
            | Self::RoutinesFolder { .. }
            | Self::SequencesFolder { .. }
            | Self::ServerObjectsFolder { .. }
            | Self::AdminFolder { .. } => None,
            _ => self.label().map(str::to_string),
        }
    }

    /// The connection this node belongs to.
    pub fn connection_id(&self) -> Option<Uuid> {
        match self {
            Self::Connection { profile, .. } => Some(profile.id),
            Self::EnvGroup { .. }
            | Self::KindGroup { .. }
            | Self::Generic { .. }
            | Self::InlineLoading { .. } => None,
            Self::DatabasesFolder { connection_id, .. }
            | Self::Database { connection_id, .. }
            | Self::Schema { connection_id, .. }
            | Self::TablesFolder { connection_id, .. }
            | Self::ViewsFolder { connection_id, .. }
            | Self::RoutinesFolder { connection_id, .. }
            | Self::Routine { connection_id, .. }
            | Self::SequencesFolder { connection_id, .. }
            | Self::Sequence { connection_id, .. }
            | Self::Relation { connection_id, .. }
            | Self::TableGroup { connection_id, .. }
            | Self::Index { connection_id, .. }
            | Self::ForeignKey { connection_id, .. }
            | Self::Trigger { connection_id, .. }
            | Self::ColumnsFolder { connection_id, .. }
            | Self::Column { connection_id, .. }
            | Self::NamespacesFolder { connection_id, .. }
            | Self::Namespace { connection_id, .. }
            | Self::ResourceFolder { connection_id, .. }
            | Self::Resource { connection_id, .. }
            | Self::ServerObjectsFolder { connection_id }
            | Self::AdminFolder { connection_id, .. }
            | Self::AdminObject { connection_id, .. }
            | Self::InlineError { connection_id, .. } => Some(*connection_id),
        }
    }

    /// The database this node belongs to, when it is below one.
    pub fn database(&self) -> Option<&str> {
        match self {
            Self::Database { name, .. } => Some(name),
            Self::Schema { database, .. }
            | Self::TablesFolder { database, .. }
            | Self::ViewsFolder { database, .. }
            | Self::RoutinesFolder { database, .. }
            | Self::Routine { database, .. }
            | Self::SequencesFolder { database, .. }
            | Self::Sequence { database, .. }
            | Self::Relation { database, .. }
            | Self::TableGroup { database, .. }
            | Self::Index { database, .. }
            | Self::ForeignKey { database, .. }
            | Self::Trigger { database, .. }
            | Self::ColumnsFolder { database, .. } => Some(database),
            Self::AdminFolder { database, .. } | Self::AdminObject { database, .. } => {
                database.as_deref()
            }
            Self::EnvGroup { .. }
            | Self::KindGroup { .. }
            | Self::Connection { .. }
            | Self::DatabasesFolder { .. }
            | Self::Column { .. }
            | Self::NamespacesFolder { .. }
            | Self::Namespace { .. }
            | Self::ResourceFolder { .. }
            | Self::Resource { .. }
            | Self::ServerObjectsFolder { .. }
            | Self::InlineError { .. }
            | Self::InlineLoading { .. }
            | Self::Generic { .. } => None,
        }
    }

    /// The schema of the folder-level nodes; empty for schema-less providers.
    pub fn schema(&self) -> Option<&str> {
        match self {
            Self::Schema { name, .. } => Some(name),
            Self::TablesFolder { schema, .. }
            | Self::ViewsFolder { schema, .. }
            | Self::RoutinesFolder { schema, .. }
            | Self::SequencesFolder { schema, .. } => Some(schema),
            _ => None,
        }
    }
}

/// One flattened, visible explorer row.
#[derive(Debug, Clone)]
pub struct ExplorerRow {
    /// Stable node id.
    pub id: NodeId,
    /// Indentation depth; environment groups sit at `0`.
    pub depth: usize,
    /// Row payload.
    pub kind: NodeKind,
    /// Whether the row can be expanded.
    pub expandable: bool,
    /// Whether the row is currently expanded.
    pub expanded: bool,
    /// Whether the row is waiting for data.
    pub loading: bool,
    /// Optional trailing tag (`RO`, counts, …).
    pub badge: Option<String>,
    /// Optional muted text rendered on the right of the label.
    pub secondary_text: Option<String>,
    /// Whether the connection row shows a small environment dot (flat service-kind grouping).
    pub show_environment: bool,
    /// Optional connection color inherited by every descendant row.
    pub color: Option<ConnectionColor>,
    /// Byte range of the filter match inside [`NodeKind::label`], for highlighting.
    pub match_range: Option<Range<usize>>,
    /// Whether the row belongs to a document database connection (MongoDB).
    pub document: bool,
}

impl ExplorerRow {
    /// Text the filter matched and the row renders.
    pub fn label(&self) -> Option<&str> {
        if self.document && matches!(self.kind, NodeKind::TablesFolder { .. }) {
            Some("Collections")
        } else {
            self.kind.label()
        }
    }
}

/// Whether a relation is a view rather than a table.
pub fn is_view(table: &TableRef) -> bool {
    table.kind.to_ascii_lowercase().contains("view")
}

/// Schema a relation belongs to; `None` and empty schemas fall back to [`DEFAULT_SCHEMA`].
pub fn schema_name(table: &TableRef) -> &str {
    table
        .schema
        .as_deref()
        .filter(|schema| !schema.is_empty())
        .unwrap_or(DEFAULT_SCHEMA)
}

/// Schema of an optional schema field, falling back to [`DEFAULT_SCHEMA`].
fn optional_schema_name(schema: Option<&str>) -> &str {
    schema
        .filter(|schema| !schema.is_empty())
        .unwrap_or(DEFAULT_SCHEMA)
}

/// The database a connection opens on.
///
/// The configured database wins when the server lists it. Without one the provider's own default
/// (`postgres` for PostgreSQL) is preferred, matching the database the session is actually
/// connected to; anything else falls back to the first listed database.
pub fn default_database<'a>(
    profile: &ConnectionProfile,
    databases: &'a [String],
) -> Option<&'a str> {
    if let Some(primary) = resolved_primary_database(profile, Some(databases))
        && let Some(database) = databases.iter().find(|database| **database == primary)
    {
        return Some(database.as_str());
    }
    databases.first().map(String::as_str)
}

/// Databases the explorer should show for `profile`.
///
/// `None` shows every server database, including ones created later. `Some` keeps the listed
/// names plus the default database, which is always visible even when it is not in the list.
/// The default is computed from the unfiltered server list (`default_db`) so hiding databases can
/// never change which one counts as the default. Matching is exact and case-sensitive.
pub fn visible_databases<'a>(
    profile: &ConnectionProfile,
    names: &'a [String],
    default_db: Option<&str>,
) -> Vec<&'a String> {
    let Some(listed) = &profile.visible_databases else {
        return names.iter().collect();
    };
    names
        .iter()
        .filter(|name| {
            default_db == Some(name.as_str()) || listed.iter().any(|visible| visible == *name)
        })
        .collect()
}

/// Whether a ready reference browses generic resources instead of SQL databases.
///
/// The service kind covers providers that are registered but not connected yet (and demo or test
/// providers that do not set the catalog flag); the catalog flag keeps the tree available for any
/// future cluster provider that implements [`kestrel_core::ResourceProvider`].
pub fn is_resource_connection(profile: &ConnectionProfile, catalog: &Catalog) -> bool {
    matches!(profile.kind, ServiceKind::Kubernetes | ServiceKind::Kafka)
        || catalog.supports_resources
}

/// The namespace a Kubernetes profile opens on, when it configured one.
pub fn default_namespace(profile: &ConnectionProfile) -> Option<&str> {
    profile
        .database
        .as_deref()
        .map(str::trim)
        .filter(|namespace| !namespace.is_empty())
}

/// The dark/light theme color bucket of a resource status level.
pub fn status_level_tone(level: StatusLevel) -> StatusTone {
    match level {
        StatusLevel::Ok => StatusTone::Ok,
        StatusLevel::Progressing => StatusTone::Progressing,
        StatusLevel::Warning => StatusTone::Warning,
        StatusLevel::Error => StatusTone::Error,
        StatusLevel::Unknown => StatusTone::Unknown,
    }
}

/// Pure color bucket the row renderer maps to a theme color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    /// Healthy.
    Ok,
    /// Working toward the desired state.
    Progressing,
    /// Degraded.
    Warning,
    /// Failed.
    Error,
    /// Unknown.
    Unknown,
}

/// The expansion path and selection that reveal a connection's first table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevealTarget {
    /// Nodes to expand, outermost first.
    pub expanded: Vec<NodeId>,
    /// Relation to select, when the database has one.
    pub selected: Option<NodeId>,
}

/// Computes what [`crate::explorer::ObjectExplorer::reveal_connection`] expands once the catalog
/// has loaded.
///
/// The database the profile opens on is expanded, then its `public` schema when the provider
/// reports one (the alphabetically first schema otherwise), then the `Tables` folder, and the
/// alphabetically first table inside that folder is selected.
pub fn reveal_target(
    connection_id: Uuid,
    profile: &ConnectionProfile,
    databases: &[String],
    tables: &[TableRef],
) -> Option<RevealTarget> {
    let database = default_database(profile, databases)?;

    let has_schemas = tables.iter().any(|table| {
        table
            .schema
            .as_deref()
            .is_some_and(|schema| !schema.is_empty())
    });
    let mut schema = String::new();
    if has_schemas {
        let mut schemas: Vec<&str> = tables.iter().map(schema_name).collect();
        schemas.sort_by(|left, right| compare_names(left, right));
        schemas.dedup();
        schema = if schemas.contains(&DEFAULT_SCHEMA) {
            DEFAULT_SCHEMA.to_string()
        } else {
            schemas.first()?.to_string()
        };
    }

    let mut expanded = vec![
        NodeId::connection(connection_id),
        NodeId::databases(connection_id),
        NodeId::database(connection_id, database),
    ];
    if has_schemas {
        expanded.push(NodeId::schema(connection_id, database, &schema));
    }
    expanded.push(NodeId::tables_folder(connection_id, database, &schema));

    let mut candidates: Vec<&TableRef> = tables
        .iter()
        .filter(|table| !has_schemas || schema_name(table) == schema)
        .collect();
    candidates.sort_by(|left, right| compare_names(&left.name, &right.name));
    let selected = candidates
        .iter()
        .find(|table| !is_view(table))
        .or_else(|| candidates.first())
        .map(|table| NodeId::relation(connection_id, database, &schema, &table.name));

    Some(RevealTarget { expanded, selected })
}

/// Flattens the profile list and its catalogs into the rows the explorer paints.
///
/// `sessions` reports the live status and catalog of one connection, `database_status` the
/// state of the session that serves one of its databases, and `has_live_session` whether any
/// session of the connection is not idle; the caller borrows all from the
/// [`crate::connections::ConnectionManager`] for the duration of the call.
///
/// With an empty `filter` every expanded node is emitted in depth-first order. A non-empty
/// `filter` (matched case-insensitively against [`NodeKind::label`]) keeps the nodes that match
/// and every ancestor of a match, force-expands those ancestors, and records the match byte range
/// for highlighting.
#[allow(clippy::too_many_arguments)]
pub fn build_visible_rows<'catalog>(
    profiles: &[ConnectionProfile],
    sessions: impl Fn(Uuid) -> (ConnectionStatus, Option<&'catalog Catalog>),
    database_status: impl Fn(Uuid, &str) -> ConnectionStatus,
    has_live_session: impl Fn(Uuid) -> bool,
    expanded: &HashSet<NodeId>,
    collapsed_envs: &HashSet<Environment>,
    filter_collapsed: &HashSet<NodeId>,
    filter: &str,
) -> Vec<ExplorerRow> {
    build_visible_rows_with_grouping(
        profiles,
        sessions,
        database_status,
        has_live_session,
        expanded,
        collapsed_envs,
        &HashSet::new(),
        filter_collapsed,
        filter,
        ExplorerGrouping::ByEnvironment,
    )
}

/// Flattens the profile list with an explicit grouping mode and collapsed kind groups.
#[allow(clippy::too_many_arguments)]
pub fn build_visible_rows_with_grouping<'catalog>(
    profiles: &[ConnectionProfile],
    sessions: impl Fn(Uuid) -> (ConnectionStatus, Option<&'catalog Catalog>),
    database_status: impl Fn(Uuid, &str) -> ConnectionStatus,
    has_live_session: impl Fn(Uuid) -> bool,
    expanded: &HashSet<NodeId>,
    collapsed_envs: &HashSet<Environment>,
    collapsed_kind_groups: &HashSet<NodeId>,
    filter_collapsed: &HashSet<NodeId>,
    filter: &str,
    grouping: ExplorerGrouping,
) -> Vec<ExplorerRow> {
    Flattener {
        profiles,
        sessions,
        database_status,
        has_live_session,
        expanded,
        collapsed_envs,
        collapsed_kind_groups,
        filter_collapsed,
        grouping,
        needle: filter.trim().to_lowercase(),
        rows: Vec::new(),
        current_color: None,
        current_document: false,
    }
    .build()
}

/// Case-insensitive ordering with a case-sensitive tie-break, matching the schema browser.
fn compare_names(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| left.cmp(right))
}

/// Byte range of the first case-insensitive occurrence of `needle` inside `label`.
///
/// The range always falls on `label`'s character boundaries, even when a character's lowercase
/// form is longer than the original (for example `İ`).
fn find_match(label: &str, needle: &str) -> Option<Range<usize>> {
    if needle.is_empty() {
        return None;
    }

    let mut lowered = String::new();
    let mut offsets = Vec::new();
    for (index, character) in label.char_indices() {
        for lowercase in character.to_lowercase() {
            let mut buffer = [0u8; 4];
            let encoded = lowercase.encode_utf8(&mut buffer);
            offsets.extend(std::iter::repeat_n(index, encoded.len()));
            lowered.push_str(encoded);
        }
    }

    let start = lowered.find(needle)?;
    let end = start + needle.len();
    let label_start = *offsets.get(start)?;
    let last_byte = *offsets.get(end - 1)?;
    let last_len = label[last_byte..].chars().next()?.len_utf8();
    Some(label_start..last_byte + last_len)
}

/// Secondary text shown on the right of a resource row.
fn resource_secondary(summary: &ResourceSummary) -> Option<String> {
    match (&summary.detail, &summary.age) {
        (Some(detail), Some(age)) => Some(format!("{detail} · {age}")),
        (Some(detail), None) => Some(detail.clone()),
        (None, Some(age)) => Some(age.clone()),
        (None, None) => None,
    }
}

/// Splits relations into sorted tables and sorted views.
fn split_relations<'t>(relations: &[&'t TableRef]) -> (Vec<&'t TableRef>, Vec<&'t TableRef>) {
    let mut tables = Vec::new();
    let mut views = Vec::new();
    for relation in relations {
        if is_view(relation) {
            views.push(*relation);
        } else {
            tables.push(*relation);
        }
    }
    tables.sort_by(|left, right| compare_names(&left.name, &right.name));
    views.sort_by(|left, right| compare_names(&left.name, &right.name));
    (tables, views)
}

/// Tree builder behind [`build_visible_rows`].
struct Flattener<'a, 'catalog, F, G, H>
where
    F: Fn(Uuid) -> (ConnectionStatus, Option<&'catalog Catalog>),
    G: Fn(Uuid, &str) -> ConnectionStatus,
    H: Fn(Uuid) -> bool,
{
    profiles: &'a [ConnectionProfile],
    sessions: F,
    database_status: G,
    has_live_session: H,
    expanded: &'a HashSet<NodeId>,
    collapsed_envs: &'a HashSet<Environment>,
    collapsed_kind_groups: &'a HashSet<NodeId>,
    filter_collapsed: &'a HashSet<NodeId>,
    grouping: ExplorerGrouping,
    needle: String,
    rows: Vec<ExplorerRow>,
    current_color: Option<ConnectionColor>,
    current_document: bool,
}

/// Connections of one environment sorted case-insensitively by name.
fn environment_members(
    profiles: &[ConnectionProfile],
    environment: Environment,
) -> Vec<&ConnectionProfile> {
    let mut members: Vec<&ConnectionProfile> = profiles
        .iter()
        .filter(|profile| profile.environment == environment)
        .collect();
    members.sort_by(|left, right| compare_names(&left.name, &right.name));
    members
}

/// Connections of one service kind sorted case-insensitively by name.
fn service_members(profiles: &[ConnectionProfile], kind: ServiceKind) -> Vec<&ConnectionProfile> {
    let mut members: Vec<&ConnectionProfile> = profiles
        .iter()
        .filter(|profile| profile.kind == kind)
        .collect();
    members.sort_by(|left, right| compare_names(&left.name, &right.name));
    members
}

/// Service kinds present in `profiles`, sorted alphabetically by their UI label.
fn sorted_service_kinds(profiles: &[ConnectionProfile]) -> Vec<ServiceKind> {
    let mut kinds: Vec<ServiceKind> = ServiceKind::ALL
        .into_iter()
        .filter(|kind| profiles.iter().any(|profile| profile.kind == *kind))
        .collect();
    kinds.sort_by(|left, right| compare_names(left.label(), right.label()));
    kinds
}

impl<'a, 'catalog, F, G, H> Flattener<'a, 'catalog, F, G, H>
where
    F: Fn(Uuid) -> (ConnectionStatus, Option<&'catalog Catalog>),
    G: Fn(Uuid, &str) -> ConnectionStatus,
    H: Fn(Uuid) -> bool,
{
    fn build(mut self) -> Vec<ExplorerRow> {
        match self.grouping {
            ExplorerGrouping::ByEnvironment => {
                for environment in env_style::GROUP_ORDER {
                    let members = environment_members(self.profiles, environment);
                    if members.is_empty() {
                        continue;
                    }
                    self.env_group(environment, &members);
                }
            }
            ExplorerGrouping::ByEnvAndKind => {
                for environment in env_style::GROUP_ORDER {
                    let members = environment_members(self.profiles, environment);
                    if members.is_empty() {
                        continue;
                    }
                    self.env_group_by_kind(environment, &members);
                }
            }
            ExplorerGrouping::ByKind => {
                for kind in sorted_service_kinds(self.profiles) {
                    let members = service_members(self.profiles, kind);
                    self.kind_group(None, kind, &members, 0);
                }
            }
        }
        self.rows
    }

    fn env_group(&mut self, environment: Environment, members: &[&ConnectionProfile]) -> bool {
        let base_expanded = !self.collapsed_envs.contains(&environment);
        let (index, matched) = self.begin(
            NodeId::env_group(environment),
            0,
            NodeKind::EnvGroup {
                environment,
                count: members.len(),
            },
            !members.is_empty(),
            base_expanded,
            false,
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            for profile in members {
                descendant |= self.connection(profile, 1);
            }
        }
        self.finish(index, matched, descendant)
    }

    fn env_group_by_kind(
        &mut self,
        environment: Environment,
        members: &[&ConnectionProfile],
    ) -> bool {
        let base_expanded = !self.collapsed_envs.contains(&environment);
        let (index, matched) = self.begin(
            NodeId::env_group(environment),
            0,
            NodeKind::EnvGroup {
                environment,
                count: members.len(),
            },
            !members.is_empty(),
            base_expanded,
            false,
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            let mut kinds: Vec<ServiceKind> = members.iter().map(|profile| profile.kind).collect();
            kinds.sort_by(|left, right| compare_names(left.label(), right.label()));
            kinds.dedup();
            for kind in kinds {
                let kind_members: Vec<&ConnectionProfile> = members
                    .iter()
                    .copied()
                    .filter(|profile| profile.kind == kind)
                    .collect();
                descendant |= self.kind_group(Some(environment), kind, &kind_members, 1);
            }
        }
        self.finish(index, matched, descendant)
    }

    fn kind_group(
        &mut self,
        environment: Option<Environment>,
        kind: ServiceKind,
        members: &[&ConnectionProfile],
        depth: usize,
    ) -> bool {
        let id = NodeId::kind_group(environment, kind);
        let base_expanded = !self.collapsed_kind_groups.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::KindGroup {
                environment,
                kind,
                count: members.len(),
            },
            !members.is_empty(),
            base_expanded,
            false,
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            for profile in members {
                descendant |= self.connection(profile, depth + 1);
            }
        }
        self.finish(index, matched, descendant)
    }

    fn connection(&mut self, profile: &ConnectionProfile, depth: usize) -> bool {
        let previous_color = self.current_color;
        self.current_color = profile.color;
        let id = NodeId::connection(profile.id);
        let (status, catalog) = (self.sessions)(profile.id);
        let previous_document = self.current_document;
        self.current_document =
            profile.kind.is_document() || catalog.is_some_and(|catalog| catalog.supports_documents);
        let has_live_session = (self.has_live_session)(profile.id);
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::Connection {
                profile: profile.clone(),
                status: status.clone(),
                has_live_session,
            },
            true,
            base_expanded,
            matches!(status, ConnectionStatus::Connecting),
            profile.read_only.then(|| "RO".to_string()),
            None,
        );
        if self.grouping == ExplorerGrouping::ByKind {
            self.rows[index].show_environment = true;
        }

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            descendant = match &status {
                ConnectionStatus::Connecting => {
                    self.inline_loading(profile.id, "connecting", depth + 1, "Connecting…")
                }
                ConnectionStatus::Failed(message) => {
                    self.inline_error(profile.id, "connect", depth + 1, message, CatalogScope::All)
                }
                ConnectionStatus::Idle => false,
                ConnectionStatus::Ready => match catalog {
                    Some(catalog) if is_resource_connection(profile, catalog) => {
                        self.namespaces_folder(profile, catalog, depth + 1)
                    }
                    Some(catalog) => {
                        let mut any = false;
                        any |= self.databases_folder(profile, catalog, depth + 1);
                        any |= self.server_objects_folder(profile, catalog, depth + 1);
                        any
                    }
                    None => false,
                },
            };
        }
        let result = self.finish(index, matched, descendant);
        self.current_color = previous_color;
        self.current_document = previous_document;
        result
    }

    fn databases_folder(
        &mut self,
        profile: &ConnectionProfile,
        catalog: &'catalog Catalog,
        depth: usize,
    ) -> bool {
        let id = NodeId::databases(profile.id);
        let databases = catalog.databases();
        let total = databases.data().map(Vec::len);
        let visible = databases.data().map(|names| {
            let default = default_database(profile, names);
            visible_databases(profile, names, default).len()
        });
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::DatabasesFolder {
                connection_id: profile.id,
                visible,
                total,
            },
            true,
            base_expanded,
            databases.is_loading(),
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            descendant = match databases {
                Loadable::Loading => {
                    self.inline_loading(profile.id, "databases", depth + 1, "Loading databases…")
                }
                Loadable::Failed(message) => self.inline_error(
                    profile.id,
                    "databases",
                    depth + 1,
                    message,
                    CatalogScope::Databases,
                ),
                Loadable::Loaded(names, _) => {
                    // The default comes from the unfiltered list; hidden databases are never
                    // emitted, so text filtering cannot reveal them either.
                    let default = default_database(profile, names);
                    let mut names = visible_databases(profile, names, default);
                    names.sort_by(|left, right| compare_names(left, right));
                    let mut any = false;
                    for name in names {
                        any |=
                            self.database(profile, name, default == Some(name.as_str()), depth + 1);
                    }
                    any
                }
                Loadable::NotLoaded => false,
            };
        }
        self.finish(index, matched, descendant)
    }

    fn namespaces_folder(
        &mut self,
        profile: &ConnectionProfile,
        catalog: &'catalog Catalog,
        depth: usize,
    ) -> bool {
        let id = NodeId::namespaces(profile.id);
        let roots = catalog.resource_roots();
        let root_kind = roots
            .data()
            .and_then(|roots| roots.first())
            .map(|summary| summary.reference.kind.clone())
            .unwrap_or_else(|| root_kind_for_service(profile.kind));
        let root_label = root_resource_label(&root_kind);
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::NamespacesFolder {
                connection_id: profile.id,
                kind: root_kind.clone(),
                label: root_label.clone(),
                count: roots.data().map(Vec::len),
            },
            true,
            base_expanded,
            roots.is_loading(),
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            descendant = match roots {
                Loadable::Loading => self.inline_loading(
                    profile.id,
                    "namespaces",
                    depth + 1,
                    &format!("Loading {}…", root_label.to_lowercase()),
                ),
                Loadable::Failed(message) => self.inline_error(
                    profile.id,
                    "namespaces",
                    depth + 1,
                    message,
                    CatalogScope::ResourceRoots,
                ),
                Loadable::Loaded(roots, _) => {
                    let namespaces = root_kind == ResourceKind::Namespace
                        || roots
                            .iter()
                            .any(|summary| summary.reference.kind == ResourceKind::Namespace);
                    if namespaces {
                        let default = default_namespace(profile).unwrap_or("default");
                        let mut roots: Vec<&ResourceSummary> = roots.iter().collect();
                        // The namespace the profile opens on always sorts first, then the rest
                        // keeps the explorer's case-insensitive name order.
                        roots.sort_by(|left, right| {
                            let left_default = default == left.reference.name.as_str();
                            let right_default = default == right.reference.name.as_str();
                            right_default.cmp(&left_default).then_with(|| {
                                compare_names(&left.reference.name, &right.reference.name)
                            })
                        });
                        let mut any = false;
                        for summary in roots {
                            let name = summary.reference.name.as_str();
                            if summary.reference.kind == ResourceKind::Namespace {
                                any |= self.namespace_node(
                                    profile.id,
                                    name,
                                    default == name,
                                    depth + 1,
                                );
                            } else {
                                any |= self.root_resource_node(profile.id, summary, depth + 1);
                            }
                        }
                        any
                    } else {
                        let mut roots: Vec<&ResourceSummary> = roots.iter().collect();
                        roots.sort_by(|left, right| {
                            compare_names(&left.reference.name, &right.reference.name)
                        });
                        let mut any = false;
                        for summary in roots {
                            any |= self.root_resource_node(profile.id, summary, depth + 1);
                        }
                        any
                    }
                }
                Loadable::NotLoaded => false,
            };
        }
        self.finish(index, matched, descendant)
    }

    /// Emits one leaf resource listed at the provider root (Redis database, vhost, bucket, job).
    fn root_resource_node(
        &mut self,
        connection_id: Uuid,
        summary: &ResourceSummary,
        depth: usize,
    ) -> bool {
        let secondary = resource_secondary(summary);
        let (index, matched) = self.begin(
            NodeId::root_resource(
                connection_id,
                &summary.reference.kind,
                &summary.reference.name,
            ),
            depth,
            NodeKind::Resource {
                connection_id,
                summary: summary.clone(),
            },
            false,
            false,
            false,
            None,
            secondary,
        );
        self.finish(index, matched, false)
    }

    fn namespace_node(
        &mut self,
        connection_id: Uuid,
        namespace: &str,
        is_default: bool,
        depth: usize,
    ) -> bool {
        let id = NodeId::namespace(connection_id, namespace);
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::Namespace {
                connection_id,
                name: namespace.to_string(),
                is_default,
            },
            true,
            base_expanded,
            false,
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            descendant = self.resource_folders(connection_id, namespace, depth + 1);
        }
        self.finish(index, matched, descendant)
    }

    /// Emits the `Pods`, `Deployments` and `Services` folders of one namespace.
    fn resource_folders(&mut self, connection_id: Uuid, namespace: &str, depth: usize) -> bool {
        let mut any = false;
        for kind in RESOURCE_CHILD_KINDS {
            any |= self.resource_folder(connection_id, namespace, &kind, depth);
        }
        any
    }

    fn resource_folder(
        &mut self,
        connection_id: Uuid,
        namespace: &str,
        kind: &ResourceKind,
        depth: usize,
    ) -> bool {
        let entry = (self.sessions)(connection_id)
            .1
            .and_then(|catalog| catalog.resource_children(namespace, kind));
        let id = NodeId::resource_folder(connection_id, namespace, kind);
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::ResourceFolder {
                connection_id,
                namespace: namespace.to_string(),
                kind: kind.clone(),
                count: entry.and_then(Loadable::data).map(Vec::len),
            },
            true,
            base_expanded,
            entry.is_some_and(Loadable::is_loading),
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            descendant = match entry {
                None | Some(Loadable::NotLoaded) => false,
                Some(Loadable::Loading) => self.inline_loading(
                    connection_id,
                    &format!("resources-{namespace}-{}", kind.label()),
                    depth + 1,
                    &format!("Loading {}…", kind.plural_label().to_lowercase()),
                ),
                Some(Loadable::Failed(message)) => self.inline_error(
                    connection_id,
                    &format!("resources-{namespace}-{}", kind.label()),
                    depth + 1,
                    message,
                    CatalogScope::ResourceKind {
                        namespace: namespace.to_string(),
                        kind: kind.clone(),
                    },
                ),
                Some(Loadable::Loaded(resources, _)) => {
                    self.resource_rows(connection_id, namespace, kind, resources, depth + 1)
                }
            };
        }
        self.finish(index, matched, descendant)
    }

    fn resource_rows(
        &mut self,
        connection_id: Uuid,
        namespace: &str,
        kind: &ResourceKind,
        resources: &[ResourceSummary],
        depth: usize,
    ) -> bool {
        let mut resources: Vec<&ResourceSummary> = resources.iter().collect();
        resources.sort_by(|left, right| compare_names(&left.reference.name, &right.reference.name));

        let mut any = false;
        for summary in resources {
            let secondary = resource_secondary(summary);
            let (index, matched) = self.begin(
                NodeId::resource(connection_id, namespace, kind, &summary.reference.name),
                depth,
                NodeKind::Resource {
                    connection_id,
                    summary: summary.clone(),
                },
                false,
                false,
                false,
                None,
                secondary,
            );
            any |= self.finish(index, matched, false);
        }
        any
    }

    fn database(
        &mut self,
        profile: &ConnectionProfile,
        database: &str,
        is_default: bool,
        depth: usize,
    ) -> bool {
        let id = NodeId::database(profile.id, database);
        let base_expanded = self.expanded.contains(&id);
        // A database the profile opens on is served by the primary session; every other database
        // gets its own lazily opened session, so its subtree only appears once that one is ready.
        let status = (self.database_status)(profile.id, database);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::Database {
                connection_id: profile.id,
                name: database.to_string(),
                is_default,
            },
            true,
            base_expanded,
            matches!(status, ConnectionStatus::Connecting),
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            let suffix = format!("db-{database}");
            descendant = match status {
                ConnectionStatus::Connecting => {
                    self.inline_loading(profile.id, &suffix, depth + 1, "Connecting…")
                }
                ConnectionStatus::Failed(message) => self.inline_error(
                    profile.id,
                    &suffix,
                    depth + 1,
                    &message,
                    CatalogScope::Tables {
                        database: Some(database.to_string()),
                        schema: None,
                    },
                ),
                // An idle database is opened by the click that expands it, so it has no children
                // yet; the next state change fills them in.
                ConnectionStatus::Idle => false,
                ConnectionStatus::Ready => {
                    let mut any = false;
                    any |= self.database_relations(profile.id, database, depth + 1);
                    any |= self.database_admin_folder(profile.id, database, depth + 1);
                    any
                }
            };
        }
        self.finish(index, matched, descendant)
    }

    /// Emits the `Server Objects` folder and its server-level kind folders when expanded.
    fn server_objects_folder(
        &mut self,
        profile: &ConnectionProfile,
        catalog: &'catalog Catalog,
        depth: usize,
    ) -> bool {
        if catalog
            .admin_kinds
            .iter()
            .all(|kind| kind.is_database_scoped())
        {
            return false;
        }
        let connection_id = profile.id;
        let id = NodeId::server_objects_folder(connection_id);
        let base_expanded = self.expanded.contains(&id);
        let loading = catalog
            .admin_kinds
            .iter()
            .filter(|kind| !kind.is_database_scoped())
            .any(|kind| {
                catalog
                    .admin_objects(None, *kind)
                    .is_some_and(Loadable::is_loading)
            });
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::ServerObjectsFolder { connection_id },
            true,
            base_expanded,
            loading,
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            let kinds: Vec<AdminObjectKind> = catalog
                .admin_kinds
                .iter()
                .copied()
                .filter(|kind| !kind.is_database_scoped())
                .collect();
            for kind in kinds {
                descendant |= self.admin_folder(connection_id, None, kind, depth + 1);
            }
        }
        self.finish(index, matched, descendant)
    }

    /// Emits `Database Principals` inside a ready database when the provider supports it.
    fn database_admin_folder(&mut self, connection_id: Uuid, database: &str, depth: usize) -> bool {
        let has_database_principals = (self.sessions)(connection_id).1.is_some_and(|catalog| {
            catalog
                .admin_kinds
                .contains(&AdminObjectKind::DatabasePrincipals)
        });
        if !has_database_principals {
            return false;
        }
        self.admin_folder(
            connection_id,
            Some(database.to_string()),
            AdminObjectKind::DatabasePrincipals,
            depth,
        )
    }

    /// Emits one administration object folder and its rows when expanded.
    fn admin_folder(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        kind: AdminObjectKind,
        depth: usize,
    ) -> bool {
        let entry = (self.sessions)(connection_id)
            .1
            .and_then(|catalog| catalog.admin_objects(database.as_deref(), kind));
        let loading = entry.is_some_and(Loadable::is_loading);
        let failure = entry.and_then(|entry| entry.error().map(str::to_string));
        let loaded = entry.and_then(Loadable::data).cloned();
        let count = loaded.as_ref().map(|list| list.objects.len());
        let partial = loaded.as_ref().is_some_and(|list| list.partial);

        let id = NodeId::admin_folder(connection_id, database.as_deref(), kind);
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::AdminFolder {
                connection_id,
                database: database.clone(),
                kind,
                count,
                partial,
            },
            true,
            base_expanded,
            loading,
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            let suffix = format!(
                "admin-{}-{}",
                database.as_deref().unwrap_or("server"),
                admin_kind_segment(kind)
            );
            descendant = if let Some(message) = failure {
                self.inline_error(
                    connection_id,
                    &suffix,
                    depth + 1,
                    &message,
                    CatalogScope::AdminObjects { database, kind },
                )
            } else if loading {
                self.inline_loading(connection_id, &suffix, depth + 1, "Loading…")
            } else if let Some(list) = loaded {
                self.admin_object_rows(
                    connection_id,
                    database.as_deref(),
                    kind,
                    &list.objects,
                    depth + 1,
                )
            } else {
                false
            };
        }
        self.finish(index, matched, descendant)
    }

    fn admin_object_rows(
        &mut self,
        connection_id: Uuid,
        database: Option<&str>,
        kind: AdminObjectKind,
        objects: &[AdminObject],
        depth: usize,
    ) -> bool {
        let mut objects: Vec<&AdminObject> = objects.iter().collect();
        objects.sort_by(|left, right| compare_names(left.name(), right.name()));
        let mut any = false;
        for object in objects {
            let (index, matched) = self.begin(
                NodeId::admin_object(connection_id, database, kind, object.name()),
                depth,
                NodeKind::AdminObject {
                    connection_id,
                    database: database.map(str::to_string),
                    kind,
                    object: object.clone(),
                },
                false,
                false,
                false,
                None,
                None,
            );
            any |= self.finish(index, matched, false);
        }
        any
    }

    fn database_relations(&mut self, connection_id: Uuid, database: &str, depth: usize) -> bool {
        let Some(catalog) = (self.sessions)(connection_id).1 else {
            return false;
        };
        match catalog.tables(Some(database), None) {
            None => false,
            Some(Loadable::Loading) => self.inline_loading(
                connection_id,
                &format!("tables-{database}"),
                depth,
                "Loading tables…",
            ),
            Some(Loadable::Failed(message)) => self.inline_error(
                connection_id,
                &format!("tables-{database}"),
                depth,
                message,
                CatalogScope::Tables {
                    database: Some(database.to_string()),
                    schema: None,
                },
            ),
            Some(Loadable::NotLoaded) => false,
            Some(Loadable::Loaded(tables, _)) => {
                let relations: Vec<&TableRef> = tables.iter().collect();
                let routines: Vec<&RoutineRef> = catalog
                    .routines(Some(database))
                    .and_then(Loadable::data)
                    .into_iter()
                    .flatten()
                    .collect();
                let sequences: Vec<&SequenceRef> = catalog
                    .sequences(Some(database))
                    .and_then(Loadable::data)
                    .into_iter()
                    .flatten()
                    .collect();
                let has_schemas = relations.iter().any(|table| {
                    table
                        .schema
                        .as_deref()
                        .is_some_and(|schema| !schema.is_empty())
                }) || routines.iter().any(|routine| {
                    routine
                        .schema
                        .as_deref()
                        .is_some_and(|schema| !schema.is_empty())
                }) || sequences.iter().any(|sequence| {
                    sequence
                        .schema
                        .as_deref()
                        .is_some_and(|schema| !schema.is_empty())
                });
                if has_schemas {
                    self.schema_groups(
                        connection_id,
                        database,
                        &relations,
                        &routines,
                        &sequences,
                        depth,
                    )
                } else {
                    self.relation_folders(
                        connection_id,
                        database,
                        "",
                        &relations,
                        &routines,
                        &sequences,
                        depth,
                    )
                }
            }
        }
    }

    fn schema_groups(
        &mut self,
        connection_id: Uuid,
        database: &str,
        relations: &[&TableRef],
        routines: &[&RoutineRef],
        sequences: &[&SequenceRef],
        depth: usize,
    ) -> bool {
        let mut schemas: Vec<String> = Vec::new();
        for relation in relations {
            schemas.push(schema_name(relation).to_string());
        }
        for routine in routines {
            schemas.push(optional_schema_name(routine.schema.as_deref()).to_string());
        }
        for sequence in sequences {
            schemas.push(optional_schema_name(sequence.schema.as_deref()).to_string());
        }
        schemas.sort_by(|left, right| compare_names(left, right));
        schemas.dedup();

        let mut any = false;
        for schema in &schemas {
            let tables: Vec<&TableRef> = relations
                .iter()
                .copied()
                .filter(|table| schema_name(table) == schema)
                .collect();
            let schema_routines: Vec<&RoutineRef> = routines
                .iter()
                .copied()
                .filter(|routine| optional_schema_name(routine.schema.as_deref()) == schema)
                .collect();
            let schema_sequences: Vec<&SequenceRef> = sequences
                .iter()
                .copied()
                .filter(|sequence| optional_schema_name(sequence.schema.as_deref()) == schema)
                .collect();
            any |= self.schema_node(
                connection_id,
                database,
                schema,
                &tables,
                &schema_routines,
                &schema_sequences,
                depth,
            );
        }
        any
    }

    #[allow(clippy::too_many_arguments)]
    fn schema_node(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        relations: &[&TableRef],
        routines: &[&RoutineRef],
        sequences: &[&SequenceRef],
        depth: usize,
    ) -> bool {
        let id = NodeId::schema(connection_id, database, schema);
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::Schema {
                connection_id,
                database: database.to_string(),
                name: schema.to_string(),
            },
            true,
            base_expanded,
            false,
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            descendant = self.relation_folders(
                connection_id,
                database,
                schema,
                relations,
                routines,
                sequences,
                depth + 1,
            );
        }
        self.finish(index, matched, descendant)
    }

    #[allow(clippy::too_many_arguments)]
    fn relation_folders(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        relations: &[&TableRef],
        routines: &[&RoutineRef],
        sequences: &[&SequenceRef],
        depth: usize,
    ) -> bool {
        let (tables, views) = split_relations(relations);
        let mut any = self.relation_folder(connection_id, database, schema, &tables, false, depth);
        if !views.is_empty() {
            any |= self.relation_folder(connection_id, database, schema, &views, true, depth);
        }
        any |= self.routines_folder(connection_id, database, schema, routines, depth);
        any |= self.sequences_folder(connection_id, database, schema, sequences, depth);
        any
    }

    fn routines_folder(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        routines: &[&RoutineRef],
        depth: usize,
    ) -> bool {
        let entry = (self.sessions)(connection_id)
            .1
            .and_then(|catalog| catalog.routines(Some(database)));
        let (count, failure) = match entry {
            Some(Loadable::Failed(message)) => (None, Some(message.clone())),
            Some(Loadable::Loaded(_, _)) if !routines.is_empty() => (Some(routines.len()), None),
            _ => return false,
        };
        let id = NodeId::routines_folder(connection_id, database, schema);
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::RoutinesFolder {
                connection_id,
                database: database.to_string(),
                schema: schema.to_string(),
                count,
            },
            true,
            base_expanded,
            false,
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            descendant = match failure {
                Some(message) => self.inline_error(
                    connection_id,
                    &format!("routines-{database}-{schema}"),
                    depth + 1,
                    &message,
                    CatalogScope::Routines {
                        database: Some(database.to_string()),
                    },
                ),
                None => self.routine_rows(connection_id, database, schema, routines, depth + 1),
            };
        }
        self.finish(index, matched, descendant)
    }

    fn routine_rows(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        routines: &[&RoutineRef],
        depth: usize,
    ) -> bool {
        let mut routines: Vec<&RoutineRef> = routines.to_vec();
        routines.sort_by(|left, right| {
            compare_names(&left.name, &right.name).then_with(|| {
                left.arguments
                    .as_deref()
                    .unwrap_or("")
                    .cmp(right.arguments.as_deref().unwrap_or(""))
            })
        });
        let mut any = false;
        for routine in routines {
            let (index, matched) = self.begin(
                NodeId::routine(connection_id, database, schema, routine),
                depth,
                NodeKind::Routine {
                    connection_id,
                    database: database.to_string(),
                    routine: routine.clone(),
                },
                false,
                false,
                false,
                None,
                None,
            );
            any |= self.finish(index, matched, false);
        }
        any
    }

    fn sequences_folder(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        sequences: &[&SequenceRef],
        depth: usize,
    ) -> bool {
        let entry = (self.sessions)(connection_id)
            .1
            .and_then(|catalog| catalog.sequences(Some(database)));
        let (count, failure) = match entry {
            Some(Loadable::Failed(message)) => (None, Some(message.clone())),
            Some(Loadable::Loaded(_, _)) if !sequences.is_empty() => (Some(sequences.len()), None),
            _ => return false,
        };
        let id = NodeId::sequences_folder(connection_id, database, schema);
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::SequencesFolder {
                connection_id,
                database: database.to_string(),
                schema: schema.to_string(),
                count,
            },
            true,
            base_expanded,
            false,
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            descendant = match failure {
                Some(message) => self.inline_error(
                    connection_id,
                    &format!("sequences-{database}-{schema}"),
                    depth + 1,
                    &message,
                    CatalogScope::Sequences {
                        database: Some(database.to_string()),
                    },
                ),
                None => self.sequence_rows(connection_id, database, schema, sequences, depth + 1),
            };
        }
        self.finish(index, matched, descendant)
    }

    fn sequence_rows(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        sequences: &[&SequenceRef],
        depth: usize,
    ) -> bool {
        let mut sequences: Vec<&SequenceRef> = sequences.to_vec();
        sequences.sort_by(|left, right| compare_names(&left.name, &right.name));
        let mut any = false;
        for sequence in sequences {
            let (index, matched) = self.begin(
                NodeId::sequence(connection_id, database, schema, sequence),
                depth,
                NodeKind::Sequence {
                    connection_id,
                    database: database.to_string(),
                    sequence: sequence.clone(),
                },
                false,
                false,
                false,
                None,
                None,
            );
            any |= self.finish(index, matched, false);
        }
        any
    }

    fn relation_folder(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        relations: &[&TableRef],
        views: bool,
        depth: usize,
    ) -> bool {
        let (id, kind) = if views {
            (
                NodeId::views_folder(connection_id, database, schema),
                NodeKind::ViewsFolder {
                    connection_id,
                    database: database.to_string(),
                    schema: schema.to_string(),
                    count: relations.len(),
                },
            )
        } else {
            (
                NodeId::tables_folder(connection_id, database, schema),
                NodeKind::TablesFolder {
                    connection_id,
                    database: database.to_string(),
                    schema: schema.to_string(),
                    count: relations.len(),
                },
            )
        };
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(id, depth, kind, true, base_expanded, false, None, None);

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            for relation in relations {
                descendant |= self.relation(connection_id, database, schema, relation, depth + 1);
            }
        }
        self.finish(index, matched, descendant)
    }

    fn relation(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &TableRef,
        depth: usize,
    ) -> bool {
        let id = NodeId::relation(connection_id, database, schema, &table.name);
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::Relation {
                connection_id,
                database: database.to_string(),
                table: table.clone(),
                is_view: is_view(table),
            },
            true,
            base_expanded,
            false,
            None,
            None,
        );

        let key = TableKey::from_ref(Some(database.to_string()), table);
        let details_loaded = (self.sessions)(connection_id)
            .1
            .and_then(|catalog| catalog.details(&key))
            .is_some_and(Loadable::is_loaded);
        let descend = if self.needle.is_empty() {
            base_expanded
        } else {
            details_loaded || (matched && base_expanded)
        };
        let mut descendant = false;
        if descend {
            if !self.needle.is_empty() && matched && base_expanded {
                let needle = mem::take(&mut self.needle);
                descendant =
                    self.relation_details(connection_id, database, schema, table, depth + 1);
                self.needle = needle;
            } else {
                descendant =
                    self.relation_details(connection_id, database, schema, table, depth + 1);
            }
        }
        self.finish(index, matched, descendant)
    }

    fn relation_details(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &TableRef,
        depth: usize,
    ) -> bool {
        let key = TableKey::from_ref(Some(database.to_string()), table);
        let entry = (self.sessions)(connection_id)
            .1
            .and_then(|catalog| catalog.details(&key));
        let suffix = format!("details-{database}-{schema}-{}", table.name);
        match entry {
            None | Some(Loadable::NotLoaded) | Some(Loadable::Loading) => {
                self.inline_loading(connection_id, &suffix, depth, "Loading details…")
            }
            Some(Loadable::Failed(message)) => {
                let message = message.clone();
                self.inline_error(
                    connection_id,
                    &suffix,
                    depth,
                    &message,
                    CatalogScope::Details(key),
                )
            }
            Some(Loadable::Loaded(details, _)) => {
                let details = details.clone();
                self.relation_details_sections(
                    connection_id,
                    database,
                    schema,
                    table,
                    &details,
                    depth,
                )
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn relation_details_sections(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &TableRef,
        details: &ObjectDetails,
        depth: usize,
    ) -> bool {
        let document = self.current_document;
        let mut any = false;
        // Document databases (MongoDB) have no fixed schema columns; only indexes are shown.
        if !document {
            any |= self.columns_folder(connection_id, database, schema, table, details, depth);
        }
        if !details.indexes.is_empty() {
            any |= self.table_group(
                connection_id,
                database,
                schema,
                table,
                details,
                TableGroupKind::Indexes,
                depth,
            );
        }
        if !document && !details.foreign_keys.is_empty() {
            any |= self.table_group(
                connection_id,
                database,
                schema,
                table,
                details,
                TableGroupKind::ForeignKeys,
                depth,
            );
        }
        if !document && !details.triggers.is_empty() {
            any |= self.table_group(
                connection_id,
                database,
                schema,
                table,
                details,
                TableGroupKind::Triggers,
                depth,
            );
        }
        any
    }

    #[allow(clippy::too_many_arguments)]
    fn columns_folder(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &TableRef,
        details: &ObjectDetails,
        depth: usize,
    ) -> bool {
        let id = NodeId::columns_folder(connection_id, database, schema, &table.name);
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::ColumnsFolder {
                connection_id,
                database: database.to_string(),
                table: table.clone(),
                count: Some(details.columns.len()),
            },
            true,
            base_expanded,
            false,
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            descendant =
                self.column_rows(connection_id, database, schema, table, details, depth + 1);
        }
        self.finish(index, matched, descendant)
    }

    fn column_rows(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &TableRef,
        details: &ObjectDetails,
        depth: usize,
    ) -> bool {
        let mut columns: Vec<&ObjectColumn> = details.columns.iter().collect();
        columns.sort_by(|left, right| compare_names(&left.name, &right.name));

        let mut any = false;
        for column in columns {
            let is_pk = column.is_pk
                || details.indexes.iter().any(|index| {
                    index.primary && index.columns.iter().any(|name| name == &column.name)
                });
            let is_fk = details
                .foreign_keys
                .iter()
                .any(|foreign_key| foreign_key.columns.iter().any(|name| name == &column.name));
            let type_name = (!column.sql_type.is_empty()).then(|| column.sql_type.clone());
            let (index, matched) = self.begin(
                NodeId::column(connection_id, database, schema, &table.name, &column.name),
                depth,
                NodeKind::Column {
                    connection_id,
                    name: column.name.clone(),
                    type_name: type_name.clone(),
                    nullable: Some(column.nullable),
                    is_pk,
                    is_fk,
                },
                false,
                false,
                false,
                None,
                type_name,
            );
            any |= self.finish(index, matched, false);
        }
        any
    }

    #[allow(clippy::too_many_arguments)]
    fn table_group(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &TableRef,
        details: &ObjectDetails,
        group: TableGroupKind,
        depth: usize,
    ) -> bool {
        let count = match group {
            TableGroupKind::Indexes => details.indexes.len(),
            TableGroupKind::ForeignKeys => details.foreign_keys.len(),
            TableGroupKind::Triggers => details.triggers.len(),
        };
        let id = NodeId::table_group(connection_id, database, schema, &table.name, group);
        let base_expanded = self.expanded.contains(&id);
        let (index, matched) = self.begin(
            id,
            depth,
            NodeKind::TableGroup {
                connection_id,
                database: database.to_string(),
                table: table.clone(),
                group,
                count,
            },
            true,
            base_expanded,
            false,
            None,
            None,
        );

        let mut descendant = false;
        if self.should_descend(base_expanded) {
            descendant = match group {
                TableGroupKind::Indexes => self.index_rows(
                    connection_id,
                    database,
                    schema,
                    table,
                    &details.indexes,
                    depth + 1,
                ),
                TableGroupKind::ForeignKeys => self.foreign_key_rows(
                    connection_id,
                    database,
                    schema,
                    table,
                    &details.foreign_keys,
                    depth + 1,
                ),
                TableGroupKind::Triggers => self.trigger_rows(
                    connection_id,
                    database,
                    schema,
                    table,
                    &details.triggers,
                    depth + 1,
                ),
            };
        }
        self.finish(index, matched, descendant)
    }

    fn index_rows(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &TableRef,
        indexes: &[ObjectIndex],
        depth: usize,
    ) -> bool {
        let mut indexes: Vec<&ObjectIndex> = indexes.iter().collect();
        indexes.sort_by(|left, right| compare_names(&left.name, &right.name));
        let mut any = false;
        for index in indexes {
            let (row_index, matched) = self.begin(
                NodeId::index(connection_id, database, schema, &table.name, &index.name),
                depth,
                NodeKind::Index {
                    connection_id,
                    database: database.to_string(),
                    index: index.clone(),
                },
                false,
                false,
                false,
                None,
                None,
            );
            any |= self.finish(row_index, matched, false);
        }
        any
    }

    fn foreign_key_rows(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &TableRef,
        foreign_keys: &[ForeignKey],
        depth: usize,
    ) -> bool {
        let mut foreign_keys: Vec<&ForeignKey> = foreign_keys.iter().collect();
        foreign_keys.sort_by(|left, right| compare_names(&left.name, &right.name));
        let mut any = false;
        for foreign_key in foreign_keys {
            let (row_index, matched) = self.begin(
                NodeId::foreign_key(
                    connection_id,
                    database,
                    schema,
                    &table.name,
                    &foreign_key.name,
                ),
                depth,
                NodeKind::ForeignKey {
                    connection_id,
                    database: database.to_string(),
                    foreign_key: foreign_key.clone(),
                },
                false,
                false,
                false,
                None,
                None,
            );
            any |= self.finish(row_index, matched, false);
        }
        any
    }

    fn trigger_rows(
        &mut self,
        connection_id: Uuid,
        database: &str,
        schema: &str,
        table: &TableRef,
        triggers: &[TriggerInfo],
        depth: usize,
    ) -> bool {
        let mut triggers: Vec<&TriggerInfo> = triggers.iter().collect();
        triggers.sort_by(|left, right| compare_names(&left.name, &right.name));
        let mut any = false;
        for trigger in triggers {
            let (row_index, matched) = self.begin(
                NodeId::trigger(connection_id, database, schema, &table.name, &trigger.name),
                depth,
                NodeKind::Trigger {
                    connection_id,
                    database: database.to_string(),
                    trigger: trigger.clone(),
                },
                false,
                false,
                false,
                None,
                None,
            );
            any |= self.finish(row_index, matched, false);
        }
        any
    }

    fn inline_loading(
        &mut self,
        connection_id: Uuid,
        suffix: &str,
        depth: usize,
        label: &str,
    ) -> bool {
        self.begin(
            NodeId::inline_loading(connection_id, suffix),
            depth,
            NodeKind::InlineLoading {
                label: label.to_string(),
            },
            false,
            false,
            true,
            None,
            None,
        );
        false
    }

    fn inline_error(
        &mut self,
        connection_id: Uuid,
        suffix: &str,
        depth: usize,
        message: &str,
        retry_scope: CatalogScope,
    ) -> bool {
        self.begin(
            NodeId::inline_error(connection_id, suffix),
            depth,
            NodeKind::InlineError {
                connection_id,
                message: message.to_string(),
                retry_scope,
            },
            false,
            false,
            false,
            None,
            None,
        );
        false
    }

    /// Pushes one row and reports its index plus whether its own label matched the filter.
    #[allow(clippy::too_many_arguments)]
    fn begin(
        &mut self,
        id: NodeId,
        depth: usize,
        kind: NodeKind,
        expandable: bool,
        expanded: bool,
        loading: bool,
        badge: Option<String>,
        secondary_text: Option<String>,
    ) -> (usize, bool) {
        let filter_label = if self.current_document && matches!(kind, NodeKind::TablesFolder { .. })
        {
            Some("Collections".to_string())
        } else {
            kind.filter_label()
        };
        let (matched, match_range) = self.label_matches(filter_label.as_deref());
        let index = self.rows.len();
        self.rows.push(ExplorerRow {
            id,
            depth,
            kind,
            expandable,
            expanded,
            loading,
            badge,
            secondary_text,
            show_environment: false,
            color: self.current_color,
            match_range,
            document: self.current_document,
        });
        (index, matched)
    }

    /// Applies the filter to a finished subtree.
    ///
    /// The row at `index` is dropped together with its children when neither it nor anything
    /// below it matched; otherwise a node with a matching descendant is force-expanded.
    fn finish(&mut self, index: usize, matched: bool, descendant: bool) -> bool {
        if self.needle.is_empty() {
            return true;
        }
        if !matched && !descendant {
            self.rows.truncate(index);
            return false;
        }
        if self.filter_collapsed.contains(&self.rows[index].id) {
            self.rows.truncate(index + 1);
            self.rows[index].expanded = false;
            return true;
        }
        if descendant {
            self.rows[index].expanded = true;
        }
        matched || descendant
    }

    fn label_matches(&self, label: Option<&str>) -> (bool, Option<Range<usize>>) {
        if self.needle.is_empty() {
            return (true, None);
        }
        let Some(label) = label else {
            return (false, None);
        };
        match find_match(label, &self.needle) {
            Some(range) => (true, Some(range)),
            None => (false, None),
        }
    }

    fn should_descend(&self, base_expanded: bool) -> bool {
        !self.needle.is_empty() || base_expanded
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Instant;

    use kestrel_core::{
        AdminObject, AdminObjectKind, AdminObjectList, AuthMethod, ConnectionColor, ForeignKey,
        ObjectColumn, ObjectDetails, ObjectIndex, PrincipalInfo, ResourceKind, ResourceRef,
        ResourceSummary, RoleAttributes, RoleInfo, RoutineKind, RoutineRef, SecretKey, ServiceKind,
        StatusLevel, TriggerInfo,
    };
    use uuid::Uuid;

    use super::*;

    fn profile(name: &str, environment: Environment, database: Option<&str>) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            name,
            ServiceKind::Postgres,
            environment,
            "localhost",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.database = database.map(str::to_string);
        profile
    }

    fn profile_of_kind(
        name: &str,
        environment: Environment,
        kind: ServiceKind,
    ) -> ConnectionProfile {
        let mut profile = profile(name, environment, None);
        profile.kind = kind;
        profile
    }

    fn relation(schema: Option<&str>, name: &str, kind: &str) -> TableRef {
        TableRef {
            schema: schema.map(str::to_string),
            name: name.to_string(),
            kind: kind.to_string(),
            row_estimate: None,
        }
    }

    fn loaded<T>(value: T) -> Loadable<T> {
        Loadable::Loaded(value, Instant::now())
    }

    fn catalog_for(database: &str, tables: Vec<TableRef>) -> Catalog {
        let mut catalog = Catalog {
            databases: loaded(vec![database.to_string()]),
            ..Catalog::default()
        };
        catalog
            .tables
            .insert((Some(database.to_string()), None), loaded(tables));
        catalog
    }

    fn details_for(
        schema: &str,
        name: &str,
        columns: Vec<ObjectColumn>,
        indexes: Vec<ObjectIndex>,
        foreign_keys: Vec<ForeignKey>,
        triggers: Vec<TriggerInfo>,
    ) -> ObjectDetails {
        ObjectDetails {
            schema: schema.to_string(),
            name: name.to_string(),
            kind: "table".to_string(),
            columns,
            indexes,
            foreign_keys,
            referenced_by: Vec::new(),
            row_estimate: None,
            triggers,
        }
    }

    fn object_column(name: &str, sql_type: &str, is_pk: bool) -> ObjectColumn {
        ObjectColumn {
            name: name.to_string(),
            sql_type: sql_type.to_string(),
            nullable: true,
            default: None,
            identity: false,
            is_pk,
        }
    }

    fn routine(schema: Option<&str>, name: &str, arguments: &str) -> RoutineRef {
        RoutineRef {
            schema: schema.map(str::to_string),
            name: name.to_string(),
            kind: RoutineKind::Function,
            arguments: Some(arguments.to_string()),
            return_type: None,
        }
    }

    fn expand(ids: &[NodeId]) -> HashSet<NodeId> {
        ids.iter().cloned().collect()
    }

    /// Flattens with every catalog-bearing profile and database reported as ready.
    fn flatten(
        profiles: &[ConnectionProfile],
        catalogs: &HashMap<Uuid, Catalog>,
        expanded: &HashSet<NodeId>,
        filter: &str,
    ) -> Vec<ExplorerRow> {
        flatten_with_statuses(
            profiles,
            catalogs,
            &HashMap::new(),
            &HashMap::new(),
            expanded,
            &HashSet::new(),
            &HashSet::new(),
            filter,
        )
    }

    /// Flattens with an explicit set of nodes the user collapsed while a filter is active.
    fn flatten_filtered(
        profiles: &[ConnectionProfile],
        catalogs: &HashMap<Uuid, Catalog>,
        expanded: &HashSet<NodeId>,
        filter_collapsed: &HashSet<NodeId>,
        filter: &str,
    ) -> Vec<ExplorerRow> {
        flatten_with_statuses(
            profiles,
            catalogs,
            &HashMap::new(),
            &HashMap::new(),
            expanded,
            &HashSet::new(),
            filter_collapsed,
            filter,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn flatten_with_statuses(
        profiles: &[ConnectionProfile],
        catalogs: &HashMap<Uuid, Catalog>,
        statuses: &HashMap<Uuid, ConnectionStatus>,
        database_statuses: &HashMap<(Uuid, String), ConnectionStatus>,
        expanded: &HashSet<NodeId>,
        collapsed: &HashSet<Environment>,
        filter_collapsed: &HashSet<NodeId>,
        filter: &str,
    ) -> Vec<ExplorerRow> {
        build_visible_rows(
            profiles,
            |id| {
                let status = statuses
                    .get(&id)
                    .cloned()
                    .unwrap_or(if catalogs.contains_key(&id) {
                        ConnectionStatus::Ready
                    } else {
                        ConnectionStatus::Idle
                    });
                (status, catalogs.get(&id))
            },
            |id, database| {
                database_statuses
                    .get(&(id, database.to_string()))
                    .cloned()
                    .unwrap_or(ConnectionStatus::Ready)
            },
            |id| {
                let status = statuses
                    .get(&id)
                    .cloned()
                    .unwrap_or(if catalogs.contains_key(&id) {
                        ConnectionStatus::Ready
                    } else {
                        ConnectionStatus::Idle
                    });
                !matches!(status, ConnectionStatus::Idle)
                    || database_statuses
                        .iter()
                        .any(|((connection_id, _), status)| {
                            *connection_id == id && !matches!(status, ConnectionStatus::Idle)
                        })
            },
            expanded,
            collapsed,
            filter_collapsed,
            filter,
        )
    }

    /// Flattens with an explicit grouping mode and collapsed service-kind groups.
    fn flatten_grouped(
        profiles: &[ConnectionProfile],
        catalogs: &HashMap<Uuid, Catalog>,
        expanded: &HashSet<NodeId>,
        collapsed_kind_groups: &HashSet<NodeId>,
        filter: &str,
        grouping: ExplorerGrouping,
    ) -> Vec<ExplorerRow> {
        build_visible_rows_with_grouping(
            profiles,
            |id| {
                let status = if catalogs.contains_key(&id) {
                    ConnectionStatus::Ready
                } else {
                    ConnectionStatus::Idle
                };
                (status, catalogs.get(&id))
            },
            |_, _| ConnectionStatus::Ready,
            |id| catalogs.contains_key(&id),
            expanded,
            &HashSet::new(),
            collapsed_kind_groups,
            &HashSet::new(),
            filter,
            grouping,
        )
    }

    fn find<'a>(rows: &'a [ExplorerRow], id: &NodeId) -> &'a ExplorerRow {
        rows.iter()
            .find(|row| &row.id == id)
            .unwrap_or_else(|| panic!("row {id:?} is visible"))
    }

    #[test]
    fn schema_less_providers_skip_schema_level() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let tables = vec![
            relation(None, "orders", "table"),
            relation(None, "users", "table"),
        ];
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog_for("app", tables));

        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::tables_folder(id, "app", ""),
        ]);
        let rows = flatten(&[profile], &catalogs, &expanded, "");

        assert!(
            !rows
                .iter()
                .any(|row| matches!(row.kind, NodeKind::Schema { .. })),
            "no schema node is inserted when no relation reports a schema"
        );
        assert!(
            !rows.iter().any(|row| row.id.0.contains("/schema:")),
            "schema-less ids stay free of a schema segment"
        );

        let folder = find(&rows, &NodeId::tables_folder(id, "app", ""));
        assert_eq!(
            find(&rows, &NodeId::database(id, "app")).depth + 1,
            folder.depth,
            "schema-less folders sit directly below the database"
        );

        let names: Vec<_> = rows
            .iter()
            .filter(|row| matches!(row.kind, NodeKind::Relation { .. }))
            .filter_map(ExplorerRow::label)
            .collect();
        assert_eq!(names, vec!["orders", "users"]);
    }

    #[test]
    fn views_are_separated_from_tables() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let tables = vec![
            relation(Some("public"), "users", "table"),
            relation(Some("public"), "active_users", "view"),
            relation(Some("public"), "orders", "table"),
            relation(Some("public"), "user_stats", "VIEW"),
        ];
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog_for("app", tables));

        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::schema(id, "app", "public"),
            NodeId::tables_folder(id, "app", "public"),
            NodeId::views_folder(id, "app", "public"),
        ]);
        let rows = flatten(&[profile], &catalogs, &expanded, "");

        let schema = find(&rows, &NodeId::schema(id, "app", "public"));
        let tables_row = find(&rows, &NodeId::tables_folder(id, "app", "public"));
        let views_row = find(&rows, &NodeId::views_folder(id, "app", "public"));
        assert_eq!(schema.depth + 1, tables_row.depth);
        assert_eq!(schema.depth + 1, views_row.depth);

        match &tables_row.kind {
            NodeKind::TablesFolder { count, .. } => assert_eq!(*count, 2),
            kind => panic!("expected a tables folder, got {kind:?}"),
        }
        match &views_row.kind {
            NodeKind::ViewsFolder { count, .. } => assert_eq!(*count, 2),
            kind => panic!("expected a views folder, got {kind:?}"),
        }

        let mut table_names = Vec::new();
        let mut view_names = Vec::new();
        for row in &rows {
            if let NodeKind::Relation { is_view, .. } = &row.kind {
                let name = row.label().expect("relations are labelled").to_string();
                if *is_view {
                    view_names.push(name);
                } else {
                    table_names.push(name);
                }
            }
        }
        assert_eq!(table_names, vec!["orders", "users"]);
        assert_eq!(view_names, vec!["active_users", "user_stats"]);
    }

    #[test]
    fn expanded_state_survives_catalog_refresh() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let path = [
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::schema(id, "app", "public"),
            NodeId::tables_folder(id, "app", "public"),
        ];
        let expanded = expand(&path);

        let mut catalogs = HashMap::new();
        catalogs.insert(
            id,
            catalog_for("app", vec![relation(Some("public"), "users", "table")]),
        );
        let before = flatten(std::slice::from_ref(&profile), &catalogs, &expanded, "");
        assert!(
            before
                .iter()
                .any(|row| row.id == NodeId::relation(id, "app", "public", "users"))
        );

        // A refresh clears and reloads the table list; the same ids must keep their state.
        catalogs.insert(
            id,
            catalog_for(
                "app",
                vec![
                    relation(Some("public"), "users", "table"),
                    relation(Some("public"), "orders", "table"),
                ],
            ),
        );
        let after = flatten(&[profile], &catalogs, &expanded, "");

        for node in &path {
            let row = find(&after, node);
            assert!(row.expanded, "node {node:?} keeps its expanded state");
        }
        assert!(
            after
                .iter()
                .any(|row| row.id == NodeId::relation(id, "app", "public", "orders"))
        );
    }

    #[test]
    fn filter_auto_expands_ancestors_and_highlights_matches() {
        let analytics = profile("Analytics", Environment::Prod, Some("app"));
        let billing = profile("Billing", Environment::Dev, Some("billing"));
        let mut catalogs = HashMap::new();
        catalogs.insert(
            analytics.id,
            catalog_for(
                "app",
                vec![
                    relation(Some("public"), "users", "table"),
                    relation(Some("public"), "orders", "table"),
                ],
            ),
        );
        catalogs.insert(
            billing.id,
            catalog_for(
                "billing",
                vec![relation(Some("public"), "invoices", "table")],
            ),
        );

        // Nothing is expanded, yet the matching leaf and its whole path are revealed.
        let rows = flatten(
            &[analytics.clone(), billing.clone()],
            &catalogs,
            &HashSet::new(),
            "USE",
        );

        let labels: Vec<_> = rows.iter().filter_map(ExplorerRow::label).collect();
        assert_eq!(
            labels,
            vec![
                "Production",
                "Analytics",
                "Databases",
                "app",
                "public",
                "Tables",
                "users"
            ]
        );

        for node in [
            NodeId::env_group(Environment::Prod),
            NodeId::connection(analytics.id),
            NodeId::databases(analytics.id),
            NodeId::database(analytics.id, "app"),
            NodeId::schema(analytics.id, "app", "public"),
            NodeId::tables_folder(analytics.id, "app", "public"),
        ] {
            assert!(
                find(&rows, &node).expanded,
                "filtered ancestors auto-expand: {node:?}"
            );
        }

        let users = rows
            .iter()
            .find(|row| row.label() == Some("users"))
            .expect("the matching relation is visible");
        assert_eq!(users.match_range, Some(0..3));
        assert!(
            !rows.iter().any(|row| row.label() == Some("Billing")),
            "connections without a match are pruned"
        );
        assert!(
            !rows.iter().any(|row| row.label() == Some("orders")),
            "non-matching siblings are pruned"
        );
    }

    #[test]
    fn all_databases_are_expandable() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let mut catalog = catalog_for("app", vec![relation(None, "users", "table")]);
        catalog.databases = loaded(vec!["analytics".to_string(), "app".to_string()]);
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);

        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::database(id, "analytics"),
        ]);
        let rows = flatten(&[profile], &catalogs, &expanded, "");

        let default = find(&rows, &NodeId::database(id, "app"));
        assert!(default.expandable, "the default database expands");
        assert!(default.expanded);
        match &default.kind {
            NodeKind::Database { is_default, .. } => assert!(is_default),
            kind => panic!("expected a database, got {kind:?}"),
        }

        let other = find(&rows, &NodeId::database(id, "analytics"));
        assert!(
            other.expandable,
            "every database expands, not only the database the connection opens on"
        );
        assert!(other.expanded, "the expanded database keeps its state");
        match &other.kind {
            NodeKind::Database { is_default, .. } => assert!(!is_default),
            kind => panic!("expected a database, got {kind:?}"),
        }
        let index = rows
            .iter()
            .position(|row| row.id == NodeId::database(id, "analytics"))
            .expect("row exists");
        assert!(
            rows.get(index + 1)
                .is_none_or(|row| row.depth <= other.depth),
            "a database without a loaded catalog contributes no children"
        );
    }

    #[test]
    fn expanding_a_secondary_database_shows_its_session_state() {
        let profile = profile("Local", Environment::Dev, None);
        let id = profile.id;
        let mut catalog = Catalog {
            databases: loaded(vec!["postgres".to_string(), "score_rp".to_string()]),
            ..Catalog::default()
        };
        catalog.tables.insert(
            (Some("postgres".to_string()), None),
            loaded(vec![relation(None, "users", "table")]),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);
        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "postgres"),
            NodeId::database(id, "score_rp"),
        ]);

        // While the database connects, its row spins and an inline loading row explains why.
        let mut database_statuses = HashMap::new();
        database_statuses.insert((id, "score_rp".to_string()), ConnectionStatus::Connecting);
        let rows = flatten_with_statuses(
            std::slice::from_ref(&profile),
            &catalogs,
            &HashMap::new(),
            &database_statuses,
            &expanded,
            &HashSet::new(),
            &HashSet::new(),
            "",
        );
        let score = find(&rows, &NodeId::database(id, "score_rp"));
        assert!(score.loading, "a connecting database row shows a spinner");
        assert!(
            rows.iter().any(|row| matches!(
                &row.kind,
                NodeKind::InlineLoading { label } if label == "Connecting…"
            )),
            "the expanded database shows its connection progress"
        );
        match &find(&rows, &NodeId::database(id, "postgres")).kind {
            NodeKind::Database { is_default, .. } => {
                assert!(
                    *is_default,
                    "without a configured database the first listed one is the default"
                );
            }
            kind => panic!("expected a database, got {kind:?}"),
        }

        // A failed session shows the error and a retry that reloads the database's tables.
        database_statuses.insert(
            (id, "score_rp".to_string()),
            ConnectionStatus::Failed("no such database".to_string()),
        );
        let rows = flatten_with_statuses(
            std::slice::from_ref(&profile),
            &catalogs,
            &HashMap::new(),
            &database_statuses,
            &expanded,
            &HashSet::new(),
            &HashSet::new(),
            "",
        );
        assert!(!find(&rows, &NodeId::database(id, "score_rp")).loading);
        let error = rows
            .iter()
            .find(|row| matches!(row.kind, NodeKind::InlineError { .. }))
            .expect("the failed database shows an inline error");
        match &error.kind {
            NodeKind::InlineError {
                message,
                retry_scope,
                ..
            } => {
                assert_eq!(message, "no such database");
                assert_eq!(
                    *retry_scope,
                    CatalogScope::Tables {
                        database: Some("score_rp".to_string()),
                        schema: None,
                    },
                    "retrying reloads the database, which reopens its session"
                );
            }
            kind => panic!("expected an inline error, got {kind:?}"),
        }

        // Once its session is ready the database renders the same schema/table/view tree.
        let mut catalog = Catalog {
            databases: loaded(vec!["postgres".to_string(), "score_rp".to_string()]),
            ..Catalog::default()
        };
        catalog.tables.insert(
            (Some("score_rp".to_string()), None),
            loaded(vec![
                relation(Some("public"), "characters", "table"),
                relation(Some("public"), "active_characters", "view"),
            ]),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);
        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "score_rp"),
            NodeId::schema(id, "score_rp", "public"),
            NodeId::tables_folder(id, "score_rp", "public"),
            NodeId::views_folder(id, "score_rp", "public"),
        ]);
        let rows = flatten(&[profile], &catalogs, &expanded, "");

        assert!(
            rows.iter()
                .any(|row| row.id == NodeId::relation(id, "score_rp", "public", "characters")),
            "the secondary database lists its tables"
        );
        assert!(
            rows.iter()
                .any(|row| row.id == NodeId::views_folder(id, "score_rp", "public")),
            "the secondary database separates its views"
        );
    }

    #[test]
    fn mongodb_tree_renders_collections_and_indexes_without_columns() {
        let mut profile = profile("Mongo", Environment::Dev, Some("app"));
        profile.kind = ServiceKind::MongoDb;
        let id = profile.id;
        let orders = TableRef {
            schema: None,
            name: "orders".to_string(),
            kind: "collection".to_string(),
            row_estimate: Some(12_430),
        };
        let key = TableKey::from_ref(Some("app".to_string()), &orders);
        let mut catalog = Catalog {
            databases: loaded(vec!["app".to_string()]),
            supports_documents: true,
            ..Catalog::default()
        };
        catalog
            .tables
            .insert((Some("app".to_string()), None), loaded(vec![orders]));
        catalog.details.insert(
            key,
            loaded(Arc::new(details_for(
                "",
                "orders",
                Vec::new(),
                vec![ObjectIndex {
                    name: "_id_".to_string(),
                    unique: true,
                    primary: true,
                    columns: vec!["_id (1)".to_string()],
                    included: Vec::new(),
                }],
                Vec::new(),
                Vec::new(),
            ))),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);

        let tables = NodeId::tables_folder(id, "app", "");
        let relation = NodeId::relation(id, "app", "", "orders");
        let indexes = NodeId::table_group(id, "app", "", "orders", TableGroupKind::Indexes);
        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            tables.clone(),
            relation.clone(),
            indexes.clone(),
        ]);
        let rows = flatten(&[profile], &catalogs, &expanded, "");

        for row in rows
            .iter()
            .filter(|row| row.kind.connection_id() == Some(id))
        {
            assert!(row.document, "document rows are marked: {:?}", row.id);
        }
        let tables_row = find(&rows, &tables);
        assert_eq!(tables_row.label(), Some("Collections"));
        assert!(
            !rows.iter().any(|row| row.label() == Some("Tables")),
            "MongoDB must not show a Tables label"
        );
        assert!(
            !rows
                .iter()
                .any(|row| matches!(row.kind, NodeKind::Schema { .. })),
            "MongoDB collections sit directly below the database"
        );
        assert!(
            !rows
                .iter()
                .any(|row| matches!(row.kind, NodeKind::ColumnsFolder { .. })),
            "MongoDB collections must not show a Columns folder"
        );
        let indexes_row = find(&rows, &indexes);
        assert_eq!(indexes_row.label(), Some("Indexes"));
        assert!(
            rows.iter()
                .any(|row| row.id == NodeId::index(id, "app", "", "orders", "_id_")),
            "index rows are emitted below Indexes"
        );
    }

    #[test]
    fn columns_render_with_type_secondary_text() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let users = relation(Some("public"), "users", "table");
        let key = TableKey::from_ref(Some("app".to_string()), &users);
        let mut catalog = catalog_for("app", vec![users]);
        catalog.details.insert(
            key,
            loaded(Arc::new(details_for(
                "public",
                "users",
                vec![
                    ObjectColumn {
                        name: "name".to_string(),
                        sql_type: "text".to_string(),
                        nullable: true,
                        default: None,
                        identity: false,
                        is_pk: false,
                    },
                    ObjectColumn {
                        name: "id".to_string(),
                        sql_type: "uuid".to_string(),
                        nullable: false,
                        default: None,
                        identity: false,
                        is_pk: true,
                    },
                ],
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ))),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);

        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::schema(id, "app", "public"),
            NodeId::tables_folder(id, "app", "public"),
            NodeId::relation(id, "app", "public", "users"),
            NodeId::columns_folder(id, "app", "public", "users"),
        ]);
        let rows = flatten(&[profile], &catalogs, &expanded, "");

        let columns: Vec<_> = rows
            .iter()
            .filter(|row| matches!(row.kind, NodeKind::Column { .. }))
            .collect();
        assert_eq!(
            columns
                .iter()
                .filter_map(|row| row.label())
                .collect::<Vec<_>>(),
            vec!["id", "name"],
            "columns are sorted case-insensitively"
        );
        assert_eq!(columns[0].secondary_text.as_deref(), Some("uuid"));
        assert_eq!(columns[1].secondary_text.as_deref(), Some("text"));

        match &columns[1].kind {
            NodeKind::Column {
                type_name,
                nullable,
                ..
            } => {
                assert_eq!(type_name.as_deref(), Some("text"));
                assert_eq!(*nullable, Some(true));
            }
            kind => panic!("expected a column, got {kind:?}"),
        }
    }

    #[test]
    fn collapsed_environment_groups_hide_their_connections() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let catalogs = HashMap::new();
        let collapsed: HashSet<Environment> = [Environment::Dev].into_iter().collect();

        let rows = flatten_with_statuses(
            &[profile],
            &catalogs,
            &HashMap::new(),
            &HashMap::new(),
            &HashSet::new(),
            &collapsed,
            &HashSet::new(),
            "",
        );

        let labels: Vec<_> = rows.iter().filter_map(ExplorerRow::label).collect();
        assert_eq!(labels, vec!["Development"]);
        assert!(!rows[0].expanded);
    }

    #[test]
    fn failed_connections_expose_a_retry_scope() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let statuses = HashMap::from([(
            id,
            ConnectionStatus::Failed("connection refused".to_string()),
        )]);
        let expanded = expand(&[NodeId::connection(id)]);

        let rows = flatten_with_statuses(
            &[profile],
            &HashMap::new(),
            &statuses,
            &HashMap::new(),
            &expanded,
            &HashSet::new(),
            &HashSet::new(),
            "",
        );

        let error = rows
            .iter()
            .find(|row| matches!(row.kind, NodeKind::InlineError { .. }))
            .expect("a failed connection shows an inline error");
        match &error.kind {
            NodeKind::InlineError {
                message,
                retry_scope,
                ..
            } => {
                assert_eq!(message, "connection refused");
                assert_eq!(*retry_scope, CatalogScope::All);
            }
            kind => panic!("expected an inline error, got {kind:?}"),
        }
        assert_eq!(error.id, NodeId::inline_error(id, "connect"));
    }

    #[test]
    fn node_ids_round_trip_to_their_connection() {
        for environment in env_style::GROUP_ORDER {
            assert_eq!(NodeId::env_group(environment).connection_id(), None);
        }
        assert_eq!(
            NodeId::inline_loading(Uuid::nil(), "x").connection_id(),
            Some(Uuid::nil())
        );

        let id = Uuid::new_v4();
        let nodes = [
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::schema(id, "app", "public"),
            NodeId::tables_folder(id, "app", "public"),
            NodeId::views_folder(id, "app", "public"),
            NodeId::relation(id, "app", "public", "users"),
            NodeId::columns_folder(id, "app", "public", "users"),
            NodeId::column(id, "app", "public", "users", "id"),
            NodeId::inline_error(id, "connect"),
        ];
        for node in nodes {
            assert_eq!(node.connection_id(), Some(id), "id {node:?}");
        }
        assert_eq!(
            NodeId::database(id, "app").database_target(),
            Some((id, "app"))
        );
        assert_eq!(NodeId::databases(id).database_target(), None);
        assert_eq!(NodeId::schema(id, "app", "public").database_target(), None);
        assert_eq!(
            NodeId::relation(id, "app", "public", "users").database_target(),
            None
        );
    }

    #[test]
    fn visible_databases_always_keeps_the_default_and_matches_exactly() {
        let names = vec![
            "analytics".to_string(),
            "app".to_string(),
            "postgres".to_string(),
            "SLOT_DEV".to_string(),
        ];
        let mut profile = profile("Local", Environment::Dev, None);

        let all = visible_databases(&profile, &names, Some("postgres"));
        assert_eq!(all, names.iter().collect::<Vec<_>>());

        profile.visible_databases = Some(vec!["analytics".to_string()]);
        let listed = visible_databases(&profile, &names, Some("postgres"));
        assert_eq!(
            listed,
            vec![&names[0], &names[2]],
            "listed databases keep server order and the default is always included"
        );

        profile.visible_databases = Some(vec!["Analytics".to_string()]);
        let wrong_case = visible_databases(&profile, &names, Some("postgres"));
        assert_eq!(
            wrong_case,
            vec![&names[2]],
            "matching is exact and case-sensitive"
        );

        profile.visible_databases = Some(Vec::new());
        let default_only = visible_databases(&profile, &names, Some("app"));
        assert_eq!(default_only, vec![&names[1]]);

        // The default is computed from the unfiltered list by the caller; a listed database that
        // is missing from the server list simply never appears.
        profile.visible_databases = Some(vec!["missing".to_string()]);
        let missing = visible_databases(&profile, &names, Some("postgres"));
        assert_eq!(missing, vec![&names[2]]);
    }

    #[test]
    fn databases_folder_only_renders_visible_databases_and_keeps_expanded_state() {
        let mut profile = profile("Local", Environment::Dev, Some("postgres"));
        profile.visible_databases = Some(vec!["analytics".to_string()]);
        let id = profile.id;
        let mut catalogs = HashMap::new();
        catalogs.insert(
            id,
            Catalog {
                databases: loaded(vec![
                    "analytics".to_string(),
                    "app".to_string(),
                    "postgres".to_string(),
                    "secret".to_string(),
                ]),
                ..Catalog::default()
            },
        );
        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "secret"),
        ]);

        let rows = flatten(std::slice::from_ref(&profile), &catalogs, &expanded, "");
        match &find(&rows, &NodeId::databases(id)).kind {
            NodeKind::DatabasesFolder { visible, total, .. } => {
                assert_eq!(*visible, Some(2));
                assert_eq!(*total, Some(4));
            }
            kind => panic!("expected a databases folder, got {kind:?}"),
        }
        let database_ids: Vec<_> = rows
            .iter()
            .filter_map(|row| match &row.kind {
                NodeKind::Database {
                    name, is_default, ..
                } => Some((name.as_str(), *is_default)),
                _ => None,
            })
            .collect();
        assert_eq!(
            database_ids,
            vec![("analytics", false), ("postgres", true)],
            "only listed and default databases are rendered"
        );

        // Filtering cannot reveal hidden databases.
        let filtered = flatten(
            std::slice::from_ref(&profile),
            &catalogs,
            &HashSet::new(),
            "secret",
        );
        assert!(
            !filtered.iter().any(|row| row.label() == Some("secret")),
            "text search must not expose a hidden database"
        );

        // A hidden database keeps its expansion state for when it becomes visible again.
        let mut unrestricted = profile.clone();
        unrestricted.visible_databases = None;
        let reopened = flatten(&[unrestricted], &catalogs, &expanded, "");
        assert!(
            find(&reopened, &NodeId::database(id, "secret")).expanded,
            "re-enabling the database restores its expanded state"
        );
    }

    #[test]
    fn default_database_prefers_the_configured_name() {
        let databases = vec!["app".to_string(), "analytics".to_string()];
        let configured = profile("Local", Environment::Dev, Some("analytics"));
        assert_eq!(default_database(&configured, &databases), Some("analytics"));

        let missing = profile("Local", Environment::Dev, Some("missing"));
        assert_eq!(
            default_database(&missing, &databases),
            Some("app"),
            "an unknown configuration falls back to the first listed database"
        );

        // Without a configured database the provider default is the one the session opened, even
        // when another database sorts first.
        let postgres = profile("Local", Environment::Dev, None);
        let server = vec![
            "app".to_string(),
            "postgres".to_string(),
            "score_rp".to_string(),
        ];
        assert_eq!(
            default_database(&postgres, &server),
            Some("postgres"),
            "the primary database is the one the provider connects to, not the first listed one"
        );
        assert_eq!(default_database(&postgres, &[]), None);
    }

    #[test]
    fn reveal_target_expands_the_public_schema_and_selects_a_table() {
        let id = Uuid::new_v4();
        let app = profile("Local", Environment::Dev, Some("app"));
        let no_database = profile("Local", Environment::Dev, None);
        let databases = vec!["app".to_string(), "analytics".to_string()];
        let tables = vec![
            relation(Some("analytics"), "events", "table"),
            relation(Some("public"), "users", "table"),
            relation(Some("public"), "active_users", "view"),
            relation(Some("public"), "accounts", "table"),
        ];

        let target = reveal_target(id, &app, &databases, &tables).expect("target");
        assert_eq!(
            target.expanded,
            vec![
                NodeId::connection(id),
                NodeId::databases(id),
                NodeId::database(id, "app"),
                NodeId::schema(id, "app", "public"),
                NodeId::tables_folder(id, "app", "public"),
            ]
        );
        assert_eq!(
            target.selected,
            Some(NodeId::relation(id, "app", "public", "accounts")),
            "the first table, not the first view, is selected"
        );

        // A schema-less provider reveals the folders directly below the database.
        let schema_less = vec![relation(None, "users", "table")];
        let target = reveal_target(id, &no_database, &databases, &schema_less).expect("target");
        assert_eq!(
            target.expanded.last(),
            Some(&NodeId::tables_folder(id, "app", ""))
        );
        assert_eq!(
            target.selected,
            Some(NodeId::relation(id, "app", "", "users"))
        );
    }

    #[test]
    fn missing_schemas_fall_back_to_public() {
        assert_eq!(schema_name(&relation(None, "users", "table")), "public");
        assert_eq!(schema_name(&relation(Some(""), "users", "table")), "public");
        assert_eq!(
            schema_name(&relation(Some("analytics"), "events", "table")),
            "analytics"
        );
    }

    fn cluster_profile(namespace: Option<&str>) -> ConnectionProfile {
        let mut profile = profile("prod-cluster", Environment::Prod, namespace);
        profile.kind = ServiceKind::Kubernetes;
        profile
    }

    #[allow(clippy::too_many_arguments)]
    fn resource(
        kind: ResourceKind,
        namespace: &str,
        name: &str,
        status: &str,
        level: StatusLevel,
        detail: &str,
        age: &str,
        containers: &[&str],
    ) -> ResourceSummary {
        ResourceSummary {
            reference: ResourceRef {
                kind,
                namespace: Some(namespace.to_string()),
                name: name.to_string(),
            },
            status: Some(status.to_string()),
            level,
            detail: (!detail.is_empty()).then(|| detail.to_string()),
            age: (!age.is_empty()).then(|| age.to_string()),
            containers: containers.iter().map(|name| (*name).to_string()).collect(),
        }
    }

    fn namespace_summary(name: &str) -> ResourceSummary {
        ResourceSummary {
            reference: ResourceRef {
                kind: ResourceKind::Namespace,
                namespace: None,
                name: name.to_string(),
            },
            status: Some("Active".to_string()),
            level: StatusLevel::Ok,
            detail: None,
            age: Some("4h".to_string()),
            containers: Vec::new(),
        }
    }

    fn root_summary(
        kind: &str,
        name: &str,
        namespace: Option<&str>,
        detail: &str,
    ) -> ResourceSummary {
        ResourceSummary {
            reference: ResourceRef {
                kind: ResourceKind::Other(kind.to_string()),
                namespace: namespace.map(str::to_string),
                name: name.to_string(),
            },
            status: None,
            level: StatusLevel::Ok,
            detail: Some(detail.to_string()),
            age: None,
            containers: Vec::new(),
        }
    }

    #[test]
    fn kubernetes_tree_lists_namespaces_and_workload_folders() {
        let profile = cluster_profile(Some("payments"));
        let id = profile.id;
        let mut catalog = Catalog {
            supports_resources: true,
            ..Catalog::default()
        };
        catalog.resources.roots = loaded(vec![
            namespace_summary("kube-system"),
            namespace_summary("default"),
            namespace_summary("payments"),
        ]);
        catalog.resources.children.insert(
            ("payments".to_string(), ResourceKind::Pod),
            loaded(vec![
                resource(
                    ResourceKind::Pod,
                    "payments",
                    "api-7d9f8c-x2k9p",
                    "Running",
                    StatusLevel::Ok,
                    "1/1 · 0 restarts",
                    "2d",
                    &["api"],
                ),
                resource(
                    ResourceKind::Pod,
                    "payments",
                    "worker-5b4c9d-m8n2q",
                    "CrashLoopBackOff",
                    StatusLevel::Error,
                    "0/1 · 7 restarts",
                    "2d",
                    &["worker"],
                ),
                resource(
                    ResourceKind::Pod,
                    "payments",
                    "billing-sync-9a1e",
                    "Pending",
                    StatusLevel::Progressing,
                    "0/1 · 0 restarts",
                    "4m",
                    &["billing-sync"],
                ),
            ]),
        );
        catalog.resources.children.insert(
            ("payments".to_string(), ResourceKind::Deployment),
            loaded(vec![resource(
                ResourceKind::Deployment,
                "payments",
                "api",
                "3/3 ready",
                StatusLevel::Ok,
                "3 updated · 3 available",
                "3d",
                &["api"],
            )]),
        );
        catalog.resources.children.insert(
            ("payments".to_string(), ResourceKind::Service),
            loaded(vec![resource(
                ResourceKind::Service,
                "payments",
                "api",
                "ClusterIP",
                StatusLevel::Ok,
                "10.96.0.10 · http 80/TCP",
                "3d",
                &[],
            )]),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);

        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::namespaces(id),
            NodeId::namespace(id, "payments"),
            NodeId::resource_folder(id, "payments", &ResourceKind::Pod),
            NodeId::resource_folder(id, "payments", &ResourceKind::Deployment),
            NodeId::resource_folder(id, "payments", &ResourceKind::Service),
        ]);
        let rows = flatten(std::slice::from_ref(&profile), &catalogs, &expanded, "");

        assert!(find(&rows, &NodeId::namespaces(id)).expanded);
        let namespace = find(&rows, &NodeId::namespace(id, "payments"));
        assert!(namespace.expandable && namespace.expanded);
        match &namespace.kind {
            NodeKind::Namespace { is_default, .. } => assert!(
                *is_default,
                "the namespace mapped to the profile default sorts first and renders strong"
            ),
            kind => panic!("expected a namespace, got {kind:?}"),
        }
        match &find(&rows, &NodeId::namespace(id, "default")).kind {
            NodeKind::Namespace { is_default, .. } => assert!(!is_default),
            kind => panic!("expected a namespace, got {kind:?}"),
        }

        let labels: Vec<_> = rows.iter().filter_map(ExplorerRow::label).collect();
        assert_eq!(
            labels,
            vec![
                "Production",
                "prod-cluster",
                "Namespaces",
                "payments",
                "Pods",
                "api-7d9f8c-x2k9p",
                "billing-sync-9a1e",
                "worker-5b4c9d-m8n2q",
                "Deployments",
                "api",
                "Services",
                "api",
                "default",
                "kube-system",
            ],
            "the default namespace sorts first and every folder lists its resources"
        );

        let pod = find(
            &rows,
            &NodeId::resource(id, "payments", &ResourceKind::Pod, "worker-5b4c9d-m8n2q"),
        );
        assert_eq!(pod.secondary_text.as_deref(), Some("0/1 · 7 restarts · 2d"));
        match &pod.kind {
            NodeKind::Resource { summary, .. } => {
                assert_eq!(summary.status.as_deref(), Some("CrashLoopBackOff"));
                assert_eq!(summary.level, StatusLevel::Error);
                assert_eq!(summary.containers, vec!["worker"]);
            }
            kind => panic!("expected a resource, got {kind:?}"),
        }

        let pending = find(
            &rows,
            &NodeId::resource(id, "payments", &ResourceKind::Pod, "billing-sync-9a1e"),
        );
        match &pending.kind {
            NodeKind::Resource { summary, .. } => {
                assert_eq!(summary.level, StatusLevel::Progressing);
            }
            kind => panic!("expected a resource, got {kind:?}"),
        }
    }

    #[test]
    fn kubernetes_filter_matches_resource_names_and_prunes_siblings() {
        let profile = cluster_profile(Some("payments"));
        let id = profile.id;
        let mut catalog = Catalog {
            supports_resources: true,
            ..Catalog::default()
        };
        catalog.resources.roots = loaded(vec![
            namespace_summary("default"),
            namespace_summary("payments"),
        ]);
        catalog.resources.children.insert(
            ("payments".to_string(), ResourceKind::Pod),
            loaded(vec![
                resource(
                    ResourceKind::Pod,
                    "payments",
                    "api-7d9f8c-x2k9p",
                    "Running",
                    StatusLevel::Ok,
                    "1/1 · 0 restarts",
                    "2d",
                    &["api"],
                ),
                resource(
                    ResourceKind::Pod,
                    "payments",
                    "worker-5b4c9d-m8n2q",
                    "CrashLoopBackOff",
                    StatusLevel::Error,
                    "0/1 · 7 restarts",
                    "2d",
                    &["worker"],
                ),
            ]),
        );
        catalog.resources.children.insert(
            ("payments".to_string(), ResourceKind::Deployment),
            loaded(vec![resource(
                ResourceKind::Deployment,
                "payments",
                "api",
                "3/3 ready",
                StatusLevel::Ok,
                "3 updated · 3 available",
                "3d",
                &["api"],
            )]),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);

        let rows = flatten(&[profile], &catalogs, &HashSet::new(), "WORKER");

        let labels: Vec<_> = rows.iter().filter_map(ExplorerRow::label).collect();
        assert_eq!(
            labels,
            vec![
                "Production",
                "prod-cluster",
                "Namespaces",
                "payments",
                "Pods",
                "worker-5b4c9d-m8n2q",
            ],
            "the matching pod keeps its whole path while its siblings are pruned"
        );
        for node in [
            NodeId::connection(id),
            NodeId::namespaces(id),
            NodeId::namespace(id, "payments"),
            NodeId::resource_folder(id, "payments", &ResourceKind::Pod),
        ] {
            assert!(
                find(&rows, &node).expanded,
                "filtered ancestors auto-expand"
            );
        }
        assert!(
            !rows
                .iter()
                .any(|row| row.label() == Some("api-7d9f8c-x2k9p")),
            "non-matching pods are pruned"
        );
        assert!(
            !rows.iter().any(|row| row.label() == Some("Deployments")),
            "folders without a match are pruned"
        );
    }

    #[test]
    fn environment_groups_follow_prod_test_dev_and_sort_their_connections() {
        let profiles = vec![
            profile("zeta", Environment::Dev, None),
            profile("alpha", Environment::Test, None),
            profile("beta", Environment::Prod, None),
            profile("Alpha Dev", Environment::Dev, None),
        ];

        let rows = flatten(&profiles, &HashMap::new(), &HashSet::new(), "");
        let labels: Vec<_> = rows.iter().filter_map(ExplorerRow::label).collect();
        assert_eq!(
            labels,
            vec![
                "Production",
                "beta",
                "Test",
                "alpha",
                "Development",
                "Alpha Dev",
                "zeta"
            ],
            "groups keep the fixed prod/test/dev order and sort names case-insensitively"
        );
        assert_eq!(rows[0].depth, 0, "environment groups sit at the root");
        assert_eq!(rows[1].depth, 1, "connections sit below their group");
    }

    #[test]
    fn resource_provider_roots_use_provider_labels_and_leaf_rows() {
        struct Case {
            service: ServiceKind,
            roots: Vec<ResourceSummary>,
            folder: &'static str,
            items: Vec<&'static str>,
        }

        let cases = vec![
            Case {
                service: ServiceKind::Redis,
                roots: vec![
                    root_summary("Database", "db1", None, "3 keys"),
                    root_summary("Database", "db0", None, "5 keys"),
                ],
                folder: "Databases",
                items: vec!["db0", "db1"],
            },
            Case {
                service: ServiceKind::RabbitMq,
                roots: vec![root_summary("VHost", "test", None, "2 queues")],
                folder: "VHosts",
                items: vec!["test"],
            },
            Case {
                service: ServiceKind::Minio,
                roots: vec![root_summary("Bucket", "photos", None, "4 objects")],
                folder: "Buckets",
                items: vec!["photos"],
            },
            Case {
                service: ServiceKind::Jenkins,
                roots: vec![root_summary("Job", "deploy", Some("backend"), "success")],
                folder: "Jobs",
                items: vec!["deploy"],
            },
        ];

        for case in cases {
            let profile = profile_of_kind("service", Environment::Dev, case.service);
            let id = profile.id;
            let mut catalog = Catalog {
                supports_resources: true,
                ..Catalog::default()
            };
            catalog.resources.roots = loaded(case.roots);
            let mut catalogs = HashMap::new();
            catalogs.insert(id, catalog);

            let expanded = expand(&[NodeId::connection(id), NodeId::namespaces(id)]);
            let rows = flatten(&[profile], &catalogs, &expanded, "");

            let mut expected = vec!["Development", "service", case.folder];
            expected.extend(case.items.iter().copied());
            let labels: Vec<_> = rows.iter().filter_map(ExplorerRow::label).collect();
            assert_eq!(labels, expected, "{:?} root tree", case.service);

            let folder_row = find(&rows, &NodeId::namespaces(id));
            assert!(folder_row.expanded);
            match &folder_row.kind {
                NodeKind::NamespacesFolder { kind, label, .. } => {
                    assert!(matches!(kind, ResourceKind::Other(_)));
                    assert_eq!(label, case.folder);
                }
                kind => panic!("expected a resource root folder, got {kind:?}"),
            }

            for item in &case.items {
                let row = rows
                    .iter()
                    .find(|row| row.label() == Some(*item))
                    .unwrap_or_else(|| panic!("{item} row is visible"));
                assert!(!row.expandable, "{item} is a leaf node");
                assert!(!row.expanded);
                match &row.kind {
                    NodeKind::Resource { connection_id, .. } => {
                        assert_eq!(*connection_id, id);
                    }
                    kind => panic!("expected a leaf resource, got {kind:?}"),
                }
                assert!(
                    row.id.connection_id() == Some(id),
                    "root resource ids stay bound to their connection"
                );
            }
            for forbidden in ["Pods", "Deployments", "Services", "Namespaces"] {
                assert!(
                    !rows.iter().any(|row| row.label() == Some(forbidden)),
                    "{:?} tree must not show Kubernetes folder {forbidden}",
                    case.service
                );
            }
        }
    }

    #[test]
    fn explorer_grouping_renders_all_three_modes_and_collapses_kind_groups() {
        let profiles = [
            profile_of_kind("ci", Environment::Prod, ServiceKind::Jenkins),
            profile_of_kind("app", Environment::Prod, ServiceKind::Postgres),
            profile_of_kind("stage", Environment::Test, ServiceKind::Postgres),
            profile_of_kind("cache", Environment::Dev, ServiceKind::Redis),
        ];
        let catalogs = HashMap::new();

        let by_env = flatten_grouped(
            &profiles,
            &catalogs,
            &HashSet::new(),
            &HashSet::new(),
            "",
            ExplorerGrouping::ByEnvironment,
        );
        assert_eq!(
            by_env
                .iter()
                .filter_map(ExplorerRow::label)
                .collect::<Vec<_>>(),
            vec![
                "Production",
                "app",
                "ci",
                "Test",
                "stage",
                "Development",
                "cache"
            ]
        );
        assert!(
            by_env
                .iter()
                .all(|row| !matches!(row.kind, NodeKind::KindGroup { .. }))
        );

        let by_env_and_kind = flatten_grouped(
            &profiles,
            &catalogs,
            &HashSet::new(),
            &HashSet::new(),
            "",
            ExplorerGrouping::ByEnvAndKind,
        );
        assert_eq!(
            by_env_and_kind
                .iter()
                .map(|row| (row.label().unwrap_or_default(), row.depth))
                .collect::<Vec<_>>(),
            vec![
                ("Production", 0),
                ("Jenkins", 1),
                ("ci", 2),
                ("PostgreSQL", 1),
                ("app", 2),
                ("Test", 0),
                ("PostgreSQL", 1),
                ("stage", 2),
                ("Development", 0),
                ("Redis", 1),
                ("cache", 2),
            ]
        );
        let prod_jenkins = find(
            &by_env_and_kind,
            &NodeId::kind_group(Some(Environment::Prod), ServiceKind::Jenkins),
        );
        match &prod_jenkins.kind {
            NodeKind::KindGroup {
                environment,
                kind,
                count,
            } => {
                assert_eq!(*environment, Some(Environment::Prod));
                assert_eq!(*kind, ServiceKind::Jenkins);
                assert_eq!(*count, 1);
            }
            kind => panic!("expected a kind group, got {kind:?}"),
        }
        assert!(prod_jenkins.expandable && prod_jenkins.expanded);

        let by_kind = flatten_grouped(
            &profiles,
            &catalogs,
            &HashSet::new(),
            &HashSet::new(),
            "",
            ExplorerGrouping::ByKind,
        );
        assert_eq!(
            by_kind
                .iter()
                .map(|row| (row.label().unwrap_or_default(), row.depth))
                .collect::<Vec<_>>(),
            vec![
                ("Jenkins", 0),
                ("ci", 1),
                ("PostgreSQL", 0),
                ("app", 1),
                ("stage", 1),
                ("Redis", 0),
                ("cache", 1),
            ]
        );
        let postgres = find(&by_kind, &NodeId::kind_group(None, ServiceKind::Postgres));
        match &postgres.kind {
            NodeKind::KindGroup {
                environment,
                kind,
                count,
            } => {
                assert_eq!(*environment, None);
                assert_eq!(*kind, ServiceKind::Postgres);
                assert_eq!(*count, 2);
            }
            kind => panic!("expected a kind group, got {kind:?}"),
        }
        assert!(
            by_kind
                .iter()
                .filter(|row| matches!(row.kind, NodeKind::Connection { .. }))
                .all(|row| row.show_environment),
            "flat service-kind grouping marks connections with an environment dot"
        );

        // Collapsing a root kind group hides its connections.
        let collapsed: HashSet<NodeId> = [NodeId::kind_group(None, ServiceKind::Postgres)]
            .into_iter()
            .collect();
        let collapsed_rows = flatten_grouped(
            &profiles,
            &catalogs,
            &HashSet::new(),
            &collapsed,
            "",
            ExplorerGrouping::ByKind,
        );
        assert_eq!(
            collapsed_rows
                .iter()
                .filter_map(ExplorerRow::label)
                .collect::<Vec<_>>(),
            vec!["Jenkins", "ci", "PostgreSQL", "Redis", "cache"]
        );
        assert!(
            !find(
                &collapsed_rows,
                &NodeId::kind_group(None, ServiceKind::Postgres)
            )
            .expanded
        );

        // Collapsing an environment-scoped kind group hides only its own connections.
        let collapsed_env_kind: HashSet<NodeId> = [NodeId::kind_group(
            Some(Environment::Prod),
            ServiceKind::Jenkins,
        )]
        .into_iter()
        .collect();
        let collapsed_env_rows = flatten_grouped(
            &profiles,
            &catalogs,
            &HashSet::new(),
            &collapsed_env_kind,
            "",
            ExplorerGrouping::ByEnvAndKind,
        );
        assert_eq!(
            collapsed_env_rows
                .iter()
                .filter_map(ExplorerRow::label)
                .collect::<Vec<_>>(),
            vec![
                "Production",
                "Jenkins",
                "PostgreSQL",
                "app",
                "Test",
                "PostgreSQL",
                "stage",
                "Development",
                "Redis",
                "cache"
            ]
        );
    }

    #[test]
    fn explorer_grouping_toggle_cycles_and_labels() {
        assert_eq!(ExplorerGrouping::default(), ExplorerGrouping::ByEnvironment);
        assert_eq!(ExplorerGrouping::ByEnvironment.label(), "Environment");
        assert_eq!(ExplorerGrouping::ByEnvAndKind.label(), "Env › Type");
        assert_eq!(ExplorerGrouping::ByKind.label(), "Service Type");
        assert_eq!(
            ExplorerGrouping::ByEnvironment.next(),
            ExplorerGrouping::ByEnvAndKind
        );
        assert_eq!(
            ExplorerGrouping::ByEnvAndKind.next(),
            ExplorerGrouping::ByKind
        );
        assert_eq!(
            ExplorerGrouping::ByKind.next(),
            ExplorerGrouping::ByEnvironment
        );
    }

    #[test]
    fn connection_color_is_inherited_by_descendants_and_not_siblings() {
        let mut colored = profile("A colored", Environment::Dev, Some("app"));
        colored.color = Some(ConnectionColor::Rose);
        let colored_id = colored.id;

        let mut connecting = profile("B connecting", Environment::Dev, None);
        connecting.color = Some(ConnectionColor::Sky);
        let connecting_id = connecting.id;

        let plain = profile("C plain", Environment::Dev, Some("app"));
        let plain_id = plain.id;

        let catalog = catalog_for("app", vec![relation(Some("public"), "users", "table")]);
        let mut catalogs = HashMap::new();
        catalogs.insert(colored_id, catalog);

        let mut statuses = HashMap::new();
        statuses.insert(colored_id, ConnectionStatus::Ready);
        statuses.insert(connecting_id, ConnectionStatus::Connecting);
        statuses.insert(plain_id, ConnectionStatus::Ready);

        let expanded = expand(&[
            NodeId::connection(colored_id),
            NodeId::databases(colored_id),
            NodeId::database(colored_id, "app"),
            NodeId::schema(colored_id, "app", "public"),
            NodeId::tables_folder(colored_id, "app", "public"),
            NodeId::connection(connecting_id),
            NodeId::connection(plain_id),
        ]);

        let rows = flatten_with_statuses(
            &[colored, connecting, plain],
            &catalogs,
            &statuses,
            &HashMap::new(),
            &expanded,
            &HashSet::new(),
            &HashSet::new(),
            "",
        );

        for id in [
            NodeId::connection(colored_id),
            NodeId::databases(colored_id),
            NodeId::database(colored_id, "app"),
            NodeId::schema(colored_id, "app", "public"),
            NodeId::tables_folder(colored_id, "app", "public"),
            NodeId::relation(colored_id, "app", "public", "users"),
        ] {
            assert_eq!(
                find(&rows, &id).color,
                Some(ConnectionColor::Rose),
                "{id:?} must inherit the connection color"
            );
        }

        assert_eq!(
            find(&rows, &NodeId::inline_loading(connecting_id, "connecting")).color,
            Some(ConnectionColor::Sky),
            "inline loading rows inherit the connection color too"
        );
        assert_eq!(
            find(&rows, &NodeId::connection(connecting_id)).color,
            Some(ConnectionColor::Sky)
        );
        assert_eq!(
            find(&rows, &NodeId::connection(plain_id)).color,
            None,
            "a sibling connection must not inherit the previous connection's color"
        );
    }

    #[test]
    fn empty_non_table_folders_are_hidden() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let users = relation(Some("public"), "users", "table");
        let key = TableKey::from_ref(Some("app".to_string()), &users);
        let mut catalog = catalog_for("app", vec![users]);
        catalog
            .routines
            .insert(Some("app".to_string()), loaded(Vec::new()));
        catalog
            .sequences
            .insert(Some("app".to_string()), loaded(Vec::new()));
        catalog.details.insert(
            key,
            loaded(Arc::new(details_for(
                "public",
                "users",
                vec![object_column("id", "integer", true)],
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ))),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);
        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::schema(id, "app", "public"),
            NodeId::tables_folder(id, "app", "public"),
            NodeId::relation(id, "app", "public", "users"),
            NodeId::columns_folder(id, "app", "public", "users"),
        ]);
        let rows = flatten(&[profile], &catalogs, &expanded, "");
        let labels: Vec<_> = rows.iter().filter_map(ExplorerRow::label).collect();
        for hidden in [
            "Views",
            "Routines",
            "Sequences",
            "Indexes",
            "Foreign Keys",
            "Triggers",
        ] {
            assert!(
                !labels.contains(&hidden),
                "empty folder {hidden} must not be rendered: {labels:?}"
            );
        }
        assert!(labels.contains(&"Tables"));
        assert!(labels.contains(&"Columns"));
    }

    #[test]
    fn routine_only_schema_is_visible_in_the_tree() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let mut catalog = catalog_for("app", Vec::new());
        let refresh_stats = routine(Some("analytics"), "refresh_stats", "");
        catalog
            .routines
            .insert(Some("app".to_string()), loaded(vec![refresh_stats.clone()]));
        catalog
            .sequences
            .insert(Some("app".to_string()), loaded(Vec::new()));
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);
        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::schema(id, "app", "analytics"),
            NodeId::routines_folder(id, "app", "analytics"),
        ]);
        let rows = flatten(&[profile], &catalogs, &expanded, "");
        assert!(
            rows.iter()
                .any(|row| row.id == NodeId::schema(id, "app", "analytics")),
            "a schema that only holds routines must still appear"
        );
        let routine_id = NodeId::routine(id, "app", "analytics", &refresh_stats);
        assert_eq!(find(&rows, &routine_id).label(), Some("refresh_stats"));
    }

    #[test]
    fn overloaded_postgres_routines_get_distinct_node_ids() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let integer_overload = routine(Some("public"), "order_total", "integer");
        let text_overload = routine(Some("public"), "order_total", "text");
        let id_integer = NodeId::routine(id, "app", "public", &integer_overload);
        let id_text = NodeId::routine(id, "app", "public", &text_overload);
        assert_ne!(id_integer, id_text);
        assert!(id_integer.0.ends_with("/r:order_total(integer)"));
        assert!(id_text.0.ends_with("/r:order_total(text)"));

        let mut catalog = catalog_for("app", Vec::new());
        catalog.routines.insert(
            Some("app".to_string()),
            loaded(vec![integer_overload, text_overload]),
        );
        catalog
            .sequences
            .insert(Some("app".to_string()), loaded(Vec::new()));
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);
        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::schema(id, "app", "public"),
            NodeId::routines_folder(id, "app", "public"),
        ]);
        let rows = flatten(&[profile], &catalogs, &expanded, "");
        let routine_rows: Vec<_> = rows
            .iter()
            .filter(|row| matches!(row.kind, NodeKind::Routine { .. }))
            .collect();
        assert_eq!(routine_rows.len(), 2);
        assert_ne!(routine_rows[0].id, routine_rows[1].id);
    }

    #[test]
    fn filtering_folder_labels_does_not_reveal_routines_or_sequences() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let mut catalog = catalog_for("app", vec![relation(Some("public"), "users", "table")]);
        catalog.routines.insert(
            Some("app".to_string()),
            loaded(vec![routine(Some("public"), "refresh_reports", "")]),
        );
        catalog.sequences.insert(
            Some("app".to_string()),
            loaded(vec![SequenceRef {
                schema: Some("public".to_string()),
                name: "order_counter".to_string(),
                data_type: "bigint".to_string(),
                start_value: Some("1".to_string()),
                increment: Some("1".to_string()),
                current_value: Some("1".to_string()),
            }]),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);

        for filter in ["routine", "routines", "seq", "sequence", "sequences"] {
            let rows = flatten(
                std::slice::from_ref(&profile),
                &catalogs,
                &HashSet::new(),
                filter,
            );
            assert!(
                rows.iter().all(|row| !matches!(
                    row.kind,
                    NodeKind::RoutinesFolder { .. }
                        | NodeKind::SequencesFolder { .. }
                        | NodeKind::Routine { .. }
                        | NodeKind::Sequence { .. }
                )),
                "{filter:?} must not match the folder labels or reveal their children: {rows:?}"
            );
        }

        let routine_rows = flatten(
            std::slice::from_ref(&profile),
            &catalogs,
            &HashSet::new(),
            "refresh_reports",
        );
        assert!(routine_rows.iter().any(
            |row| matches!(&row.kind, NodeKind::Routine { routine, .. } if routine.name == "refresh_reports")
        ));
        let sequence_rows = flatten(&[profile], &catalogs, &HashSet::new(), "order_counter");
        assert!(sequence_rows.iter().any(
            |row| matches!(&row.kind, NodeKind::Sequence { sequence, .. } if sequence.name == "order_counter")
        ));
    }

    #[test]
    fn filtering_index_does_not_reveal_tables() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let users = relation(Some("public"), "users", "table");
        let key = TableKey::from_ref(Some("app".to_string()), &users);
        let mut catalog = catalog_for("app", vec![users]);
        catalog.details.insert(
            key,
            loaded(Arc::new(details_for(
                "public",
                "users",
                vec![object_column("id", "integer", true)],
                vec![ObjectIndex {
                    name: "users_pkey".to_string(),
                    unique: true,
                    primary: true,
                    columns: vec!["id".to_string()],
                    included: Vec::new(),
                }],
                Vec::new(),
                Vec::new(),
            ))),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);
        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::schema(id, "app", "public"),
            NodeId::tables_folder(id, "app", "public"),
        ]);

        let rows = flatten(
            std::slice::from_ref(&profile),
            &catalogs,
            &expanded,
            "index",
        );
        assert!(
            rows.iter()
                .all(|row| !matches!(row.kind, NodeKind::Relation { .. })),
            "the Indexes folder label must not match the filter and reveal every table: {rows:?}"
        );

        let matched = flatten(&[profile], &catalogs, &expanded, "users_pkey");
        assert!(
            matched.iter().any(
                |row| matches!(&row.kind, NodeKind::Relation { table, .. } if table.name == "users")
            ),
            "an actual index match still reveals its table"
        );
        assert!(matched.iter().any(
            |row| matches!(&row.kind, NodeKind::Index { index, .. } if index.name == "users_pkey")
        ));
    }

    #[test]
    fn filter_collapsed_nodes_stay_visible_without_their_matching_children() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let users = relation(Some("public"), "users", "table");
        let key = TableKey::from_ref(Some("app".to_string()), &users);
        let mut catalog = catalog_for(
            "app",
            vec![
                users.clone(),
                relation(Some("public"), "user_stats", "view"),
            ],
        );
        catalog.details.insert(
            key,
            loaded(Arc::new(details_for(
                "public",
                "users",
                vec![object_column("user_id", "integer", true)],
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ))),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);
        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::schema(id, "app", "public"),
            NodeId::tables_folder(id, "app", "public"),
            NodeId::relation(id, "app", "public", "users"),
            NodeId::columns_folder(id, "app", "public", "users"),
        ]);

        let rows = flatten_filtered(
            std::slice::from_ref(&profile),
            &catalogs,
            &expanded,
            &HashSet::new(),
            "user",
        );
        let tables = NodeId::tables_folder(id, "app", "public");
        let views = NodeId::views_folder(id, "app", "public");
        let users_row = NodeId::relation(id, "app", "public", "users");
        let stats_row = NodeId::relation(id, "app", "public", "user_stats");
        assert!(find(&rows, &tables).expanded);
        assert!(find(&rows, &views).expanded);
        assert!(rows.iter().any(|row| row.id == users_row));
        assert!(rows.iter().any(|row| row.id == stats_row));
        assert!(rows.iter().any(|row| row.label() == Some("user_id")));

        // Collapsing the Views folder hides its matching view but keeps the folder row visible.
        let collapsed: HashSet<NodeId> = [views.clone()].into_iter().collect();
        let rows = flatten_filtered(
            std::slice::from_ref(&profile),
            &catalogs,
            &expanded,
            &collapsed,
            "user",
        );
        assert!(rows.iter().any(|row| row.id == views));
        assert!(!find(&rows, &views).expanded);
        assert!(rows.iter().all(|row| row.id != stats_row));
        assert!(find(&rows, &tables).expanded);
        assert!(rows.iter().any(|row| row.id == users_row));

        // Collapsing the Tables folder hides its matching table while Views stays expanded.
        let collapsed: HashSet<NodeId> = [tables.clone()].into_iter().collect();
        let rows = flatten_filtered(
            std::slice::from_ref(&profile),
            &catalogs,
            &expanded,
            &collapsed,
            "user",
        );
        assert!(rows.iter().any(|row| row.id == tables));
        assert!(!find(&rows, &tables).expanded);
        assert!(rows.iter().all(|row| row.id != users_row));
        assert!(find(&rows, &views).expanded);
        assert!(rows.iter().any(|row| row.id == stats_row));

        // Collapsing a matched expanded relation hides its columns and marks it collapsed.
        let collapsed: HashSet<NodeId> = [users_row.clone()].into_iter().collect();
        let rows = flatten_filtered(
            std::slice::from_ref(&profile),
            &catalogs,
            &expanded,
            &collapsed,
            "user",
        );
        assert!(rows.iter().any(|row| row.id == users_row));
        assert!(!find(&rows, &users_row).expanded);
        assert!(rows.iter().all(|row| row.label() != Some("user_id")));

        // Collapsing a schema, a database or a connection keeps that ancestor row visible while
        // hiding every matching descendant below it.
        let schema = NodeId::schema(id, "app", "public");
        let database = NodeId::database(id, "app");
        let connection = NodeId::connection(id);
        for (node, hidden) in [
            (&schema, vec![tables.clone(), views.clone()]),
            (
                &database,
                vec![schema.clone(), tables.clone(), views.clone()],
            ),
            (
                &connection,
                vec![NodeId::databases(id), database.clone(), schema.clone()],
            ),
        ] {
            let collapsed: HashSet<NodeId> = [node.clone()].into_iter().collect();
            let rows = flatten_filtered(
                std::slice::from_ref(&profile),
                &catalogs,
                &expanded,
                &collapsed,
                "user",
            );
            let row = find(&rows, node);
            assert!(!row.expanded, "{node:?} is collapsed");
            assert!(
                rows.iter().any(|candidate| candidate.id == *node),
                "{node:?} stays visible"
            );
            for hidden in hidden {
                assert!(
                    rows.iter().all(|candidate| candidate.id != hidden),
                    "{hidden:?} is hidden below collapsed {node:?}"
                );
            }
        }
    }

    #[test]
    fn expanding_a_matched_table_under_a_filter_shows_its_children() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let users = relation(Some("public"), "users", "table");
        let key = TableKey::from_ref(Some("app".to_string()), &users);
        let mut catalog = catalog_for("app", vec![users]);
        catalog.details.insert(
            key,
            loaded(Arc::new(details_for(
                "public",
                "users",
                vec![
                    object_column("id", "integer", true),
                    object_column("name", "text", false),
                ],
                vec![ObjectIndex {
                    name: "users_pkey".to_string(),
                    unique: true,
                    primary: true,
                    columns: vec!["id".to_string()],
                    included: Vec::new(),
                }],
                Vec::new(),
                Vec::new(),
            ))),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);
        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::schema(id, "app", "public"),
            NodeId::tables_folder(id, "app", "public"),
            NodeId::relation(id, "app", "public", "users"),
            NodeId::columns_folder(id, "app", "public", "users"),
            NodeId::table_group(id, "app", "public", "users", TableGroupKind::Indexes),
        ]);

        let rows = flatten(&[profile], &catalogs, &expanded, "users");
        let labels: Vec<_> = rows.iter().filter_map(ExplorerRow::label).collect();
        assert!(labels.contains(&"users"));
        assert!(labels.contains(&"Columns"), "{labels:?}");
        assert!(labels.contains(&"id"), "{labels:?}");
        assert!(labels.contains(&"name"), "{labels:?}");
        assert!(labels.contains(&"Indexes"), "{labels:?}");
        assert!(labels.contains(&"users_pkey"), "{labels:?}");
    }

    const ADMIN_ROLES_AND_DB_PRINCIPALS: &[AdminObjectKind] =
        &[AdminObjectKind::Roles, AdminObjectKind::DatabasePrincipals];
    const ADMIN_DB_PRINCIPALS_ONLY: &[AdminObjectKind] = &[AdminObjectKind::DatabasePrincipals];

    fn admin_role(name: &str, can_login: bool) -> AdminObject {
        AdminObject::Role(RoleInfo {
            name: name.to_string(),
            comment: None,
            attributes: RoleAttributes {
                can_login,
                ..RoleAttributes::default()
            },
            is_system: false,
        })
    }

    fn admin_principal(name: &str, is_role: bool) -> AdminObject {
        AdminObject::Principal(PrincipalInfo {
            name: name.to_string(),
            type_code: if is_role { "R" } else { "S" }.to_string(),
            type_desc: if is_role { "SQL_ROLE" } else { "SQL_LOGIN" }.to_string(),
            is_role,
            is_fixed: false,
            is_disabled: false,
            default_database: None,
            default_schema: None,
            login_name: None,
            owner: None,
        })
    }

    fn admin_list(objects: Vec<AdminObject>) -> Loadable<Arc<AdminObjectList>> {
        loaded(Arc::new(AdminObjectList {
            objects,
            partial: false,
        }))
    }

    #[test]
    fn admin_tree_shows_server_objects_and_database_principals() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let mut catalog = catalog_for("app", Vec::new());
        catalog.admin_kinds = ADMIN_ROLES_AND_DB_PRINCIPALS;
        catalog.admin_objects.insert(
            (None, AdminObjectKind::Roles),
            admin_list(vec![
                admin_role("analyst", true),
                admin_role("readers", false),
            ]),
        );
        catalog.admin_objects.insert(
            (Some("app".to_string()), AdminObjectKind::DatabasePrincipals),
            admin_list(vec![admin_principal("app_user", false)]),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);

        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
            NodeId::server_objects_folder(id),
            NodeId::admin_folder(id, None, AdminObjectKind::Roles),
            NodeId::admin_folder(id, Some("app"), AdminObjectKind::DatabasePrincipals),
        ]);
        let rows = flatten(std::slice::from_ref(&profile), &catalogs, &expanded, "");

        assert_eq!(
            NodeId::server_objects_folder(id).0,
            format!("conn:{id}/srv")
        );
        assert_eq!(
            NodeId::admin_folder(id, None, AdminObjectKind::Roles).0,
            format!("conn:{id}/srv/roles")
        );
        assert_eq!(
            NodeId::admin_folder(id, Some("app"), AdminObjectKind::DatabasePrincipals).0,
            format!("conn:{id}/db:app/admin/database_principals")
        );
        assert_eq!(
            NodeId::admin_object(id, None, AdminObjectKind::Roles, "analyst").0,
            format!("conn:{id}/srv/roles/o:analyst")
        );

        let server_objects = find(&rows, &NodeId::server_objects_folder(id));
        assert_eq!(server_objects.label(), Some("Server Objects"));
        match &find(
            &rows,
            &NodeId::admin_folder(id, None, AdminObjectKind::Roles),
        )
        .kind
        {
            NodeKind::AdminFolder {
                database,
                kind,
                count,
                partial,
                ..
            } => {
                assert_eq!(database, &None);
                assert_eq!(*kind, AdminObjectKind::Roles);
                assert_eq!(*count, Some(2));
                assert!(!*partial);
            }
            kind => panic!("expected an admin folder, got {kind:?}"),
        }
        assert!(rows.iter().any(|row| row.label() == Some("analyst")));
        assert!(rows.iter().any(|row| row.label() == Some("readers")));
        assert!(
            rows.iter()
                .any(|row| row.label() == Some("Database Principals"))
        );
        let principal = find(
            &rows,
            &NodeId::admin_object(
                id,
                Some("app"),
                AdminObjectKind::DatabasePrincipals,
                "app_user",
            ),
        );
        match &principal.kind {
            NodeKind::AdminObject {
                database,
                kind,
                object,
                ..
            } => {
                assert_eq!(database.as_deref(), Some("app"));
                assert_eq!(*kind, AdminObjectKind::DatabasePrincipals);
                assert_eq!(object.name(), "app_user");
            }
            kind => panic!("expected an admin object, got {kind:?}"),
        }

        // Database Principals is rendered inside the Ready database branch even when the
        // tables list failed, while the failed tables list keeps its inline error.
        let mut failing_catalog = Catalog {
            databases: loaded(vec!["app".to_string()]),
            admin_kinds: ADMIN_ROLES_AND_DB_PRINCIPALS,
            ..Catalog::default()
        };
        failing_catalog.tables.insert(
            (Some("app".to_string()), None),
            Loadable::Failed("tables failed".to_string()),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, failing_catalog);
        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
        ]);
        let rows = flatten(std::slice::from_ref(&profile), &catalogs, &expanded, "");
        assert!(rows.iter().any(|row| matches!(
            &row.kind,
            NodeKind::AdminFolder { kind, database, .. }
                if *kind == AdminObjectKind::DatabasePrincipals
                    && database.as_deref() == Some("app")
        )));
        assert!(rows.iter().any(|row| matches!(
            &row.kind,
            NodeKind::InlineError { message, .. } if message == "tables failed"
        )));

        // A provider with only database-scoped admin kinds has no Server Objects folder.
        let mut catalog = catalog_for("app", Vec::new());
        catalog.admin_kinds = ADMIN_DB_PRINCIPALS_ONLY;
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);
        let expanded = expand(&[
            NodeId::connection(id),
            NodeId::databases(id),
            NodeId::database(id, "app"),
        ]);
        let rows = flatten(std::slice::from_ref(&profile), &catalogs, &expanded, "");
        assert!(
            !rows
                .iter()
                .any(|row| matches!(row.kind, NodeKind::ServerObjectsFolder { .. })),
            "database-scoped kinds alone do not show Server Objects"
        );
        assert!(rows.iter().any(|row| matches!(
            &row.kind,
            NodeKind::AdminFolder { kind, .. } if *kind == AdminObjectKind::DatabasePrincipals
        )));

        // A provider without an admin capability shows neither admin folder.
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog_for("app", Vec::new()));
        let rows = flatten(
            &[profile],
            &catalogs,
            &expand(&[
                NodeId::connection(id),
                NodeId::databases(id),
                NodeId::database(id, "app"),
            ]),
            "",
        );
        assert!(rows.iter().all(|row| !matches!(
            row.kind,
            NodeKind::ServerObjectsFolder { .. } | NodeKind::AdminFolder { .. }
        )));
    }

    #[test]
    fn admin_filter_skips_folder_labels_and_uses_filter_collapsed() {
        let profile = profile("Local", Environment::Dev, Some("app"));
        let id = profile.id;
        let mut catalog = catalog_for("app", Vec::new());
        catalog.admin_kinds = &[AdminObjectKind::Roles];
        catalog.admin_objects.insert(
            (None, AdminObjectKind::Roles),
            admin_list(vec![admin_role("analyst", true)]),
        );
        let mut catalogs = HashMap::new();
        catalogs.insert(id, catalog);

        let rows = flatten(
            std::slice::from_ref(&profile),
            &catalogs,
            &expand(&[NodeId::connection(id)]),
            "role",
        );
        assert!(
            !rows
                .iter()
                .any(|row| matches!(row.kind, NodeKind::AdminFolder { .. })),
            "the Roles folder label must not match the filter: {rows:?}"
        );
        assert!(rows.iter().all(|row| row.label() != Some("Roles")));

        let rows = flatten(
            std::slice::from_ref(&profile),
            &catalogs,
            &expand(&[NodeId::connection(id)]),
            "analyst",
        );
        let roles_folder = NodeId::admin_folder(id, None, AdminObjectKind::Roles);
        assert!(find(&rows, &roles_folder).expanded);
        let role = find(
            &rows,
            &NodeId::admin_object(id, None, AdminObjectKind::Roles, "analyst"),
        );
        assert_eq!(role.label(), Some("analyst"));
        assert!(role.match_range.is_some());

        let rows = flatten_filtered(
            &[profile],
            &catalogs,
            &expand(&[NodeId::connection(id)]),
            &expand(std::slice::from_ref(&roles_folder)),
            "analyst",
        );
        let roles_folder_row = find(&rows, &roles_folder);
        assert!(
            !roles_folder_row.expanded,
            "filter_collapsed collapses Roles"
        );
        assert!(
            !rows.iter().any(|row| row.label() == Some("analyst")),
            "collapsing Roles while filtering hides matching roles"
        );
    }
}
