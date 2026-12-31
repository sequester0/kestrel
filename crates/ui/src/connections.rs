//! Connection sessions and the catalog data the explorer views render.
//!
//! [`ConnectionManager`] owns one primary session per connection profile plus, lazily, one
//! secondary session for every other database the user expands. A session holds the live provider
//! handles, the generation counter that guards against stale asynchronous results, and the
//! lazily loaded [`Catalog`]. Views never open connections themselves: they borrow a session
//! through the manager, so closing one panel cannot tear down a connection another panel still
//! uses.
//!
//! Every asynchronous operation captures the session generation it was started for. When a
//! disconnect, a reconnect or a profile removal bumps the generation, catalog results are dropped
//! and a connection that arrives late is disconnected immediately instead of being leaked.
//!
//! A provider only sees the objects of the database it connected to, so a database other than the
//! profile's primary one needs its own provider handle. [`Session::db_sessions`] keeps those,
//! keyed by database name, exactly like the primary session but with their own generation guard.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::{App, Context, Entity, EventEmitter, Task};
use kestrel_core::{
    AdminObjectKind, AdminObjectList, CiCdProvider, CollectionType, ColumnMeta, ConnectionProfile,
    ConnectionProvider, CoreError, CoreResult, Dialect, DocumentProvider, KeyValueProvider,
    LogStreamProvider, ObjectColumn, ObjectDetails, ObjectIndex, ObjectStorageProvider,
    QueueProvider, ResourceKind, ResourceProvider, ResourceSummary, RoutineRef, SequenceRef,
    ServiceKind, SqlAdminProvider, SqlProvider, SshHostKey, TableRef,
};
use uuid::Uuid;

use crate::runtime;
use crate::state::{AppServices, ProfilesModel};

/// Lazily loaded catalog data with the state of its last fetch.
#[derive(Debug, Clone)]
pub enum Loadable<T> {
    /// Nothing has been requested yet.
    NotLoaded,
    /// A fetch is in flight.
    Loading,
    /// The data was fetched at the given instant.
    Loaded(T, Instant),
    /// The last fetch failed.
    Failed(String),
}

// A manual impl avoids the spurious `T: Default` bound `#[derive(Default)]` would add.
#[allow(clippy::derivable_impls)]
impl<T> Default for Loadable<T> {
    fn default() -> Self {
        Self::NotLoaded
    }
}

impl<T> Loadable<T> {
    /// Whether a fetch is currently in flight.
    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }

    /// Whether data has been loaded successfully.
    pub fn is_loaded(&self) -> bool {
        matches!(self, Self::Loaded(..))
    }

    /// The loaded data, if any.
    pub fn data(&self) -> Option<&T> {
        match self {
            Self::Loaded(data, _) => Some(data),
            Self::NotLoaded | Self::Loading | Self::Failed(_) => None,
        }
    }

    /// The error of the last failed fetch, if any.
    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Failed(message) => Some(message),
            Self::NotLoaded | Self::Loading | Self::Loaded(..) => None,
        }
    }
}

/// Identifies the columns of one relation inside the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TableKey {
    /// Database/catalog the relation lives in, when the server has databases.
    pub database: Option<String>,
    /// Schema/namespace the relation lives in, when the server has schemas.
    pub schema: Option<String>,
    /// Relation name.
    pub name: String,
}

impl TableKey {
    /// Builds a key for `table` inside `database`.
    pub fn from_ref(database: Option<String>, table: &TableRef) -> Self {
        Self {
            database,
            schema: table.schema.clone(),
            name: table.name.clone(),
        }
    }
}

/// The part of the catalog a refresh or change event applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogScope {
    /// The whole catalog.
    All,
    /// The list of databases.
    Databases,
    /// The table list of one database/schema pair.
    Tables {
        /// Database the tables were listed from.
        database: Option<String>,
        /// Schema the tables were listed from.
        schema: Option<String>,
    },
    /// The column list of one relation.
    Columns(TableKey),
    /// The routine list of one database.
    Routines {
        /// Database the routines were listed from.
        database: Option<String>,
    },
    /// The sequence list of one database.
    Sequences {
        /// Database the sequences were listed from.
        database: Option<String>,
    },
    /// The detailed object metadata (columns, indexes, keys, triggers) of one relation.
    Details(TableKey),
    /// The root resource list (Kubernetes namespaces, for example).
    ResourceRoots,
    /// The child resources of one namespace.
    ResourceKind {
        /// Namespace the resources were listed from.
        namespace: String,
        /// Kind of the listed resources.
        kind: ResourceKind,
    },
    /// The administration object list of one database (or the whole server when `database` is
    /// `None`) and kind.
    AdminObjects {
        /// Database the objects were listed from; `None` lists server-level objects.
        database: Option<String>,
        /// Kind of the listed administration objects.
        kind: AdminObjectKind,
    },
}

/// Lazily loaded generic resources of one connection.
///
/// Kubernetes (and future cluster providers) expose a two-level tree: a root list of namespaces
/// and one child list per `(namespace, kind)` pair. Both levels are cached independently so a
/// namespace or a single kind can be refreshed without reloading the whole cluster.
#[derive(Default)]
pub struct ResourceCatalog {
    /// Root resources (Kubernetes namespaces).
    pub roots: Loadable<Vec<ResourceSummary>>,
    /// Resource lists keyed by `(namespace, kind)`.
    #[allow(clippy::type_complexity)]
    pub children: HashMap<(String, ResourceKind), Loadable<Vec<ResourceSummary>>>,
}

impl ResourceCatalog {
    /// The resource list of one namespace/kind pair, when it was requested before.
    pub fn children(
        &self,
        namespace: &str,
        kind: &ResourceKind,
    ) -> Option<&Loadable<Vec<ResourceSummary>>> {
        self.children.get(&(namespace.to_string(), kind.clone()))
    }

    /// Drops every loaded and in-flight entry.
    pub fn clear(&mut self) {
        self.roots = Loadable::NotLoaded;
        self.children.clear();
    }
}

/// Catalog data loaded for one connection, keyed by the scope it belongs to.
#[derive(Default)]
pub struct Catalog {
    /// Database list of the session.
    pub databases: Loadable<Vec<String>>,
    /// Table lists keyed by `(database, schema)`.
    #[allow(clippy::type_complexity)]
    pub tables: HashMap<(Option<String>, Option<String>), Loadable<Vec<TableRef>>>,
    /// Column lists keyed by relation.
    pub columns: HashMap<TableKey, Loadable<Vec<ColumnMeta>>>,
    /// Routine lists keyed by database.
    pub routines: HashMap<Option<String>, Loadable<Vec<RoutineRef>>>,
    /// Sequence lists keyed by database.
    pub sequences: HashMap<Option<String>, Loadable<Vec<SequenceRef>>>,
    /// Detailed object metadata lists keyed by relation.
    pub details: HashMap<TableKey, Loadable<Arc<ObjectDetails>>>,
    /// Generic resource lists of providers that browse clusters.
    pub resources: ResourceCatalog,
    /// Whether the live provider exposes [`ResourceProvider`].
    pub supports_resources: bool,
    /// Whether the live provider exposes [`DocumentProvider`].
    pub supports_documents: bool,
    /// Administration object lists keyed by `(database, kind)`; `database` is `None` for
    /// server-level objects.
    #[allow(clippy::type_complexity)]
    pub admin_objects: HashMap<(Option<String>, AdminObjectKind), Loadable<Arc<AdminObjectList>>>,
    /// Administration object kinds supported by the live provider.
    pub admin_kinds: &'static [AdminObjectKind],
}

impl Catalog {
    /// The database list load state.
    pub fn databases(&self) -> &Loadable<Vec<String>> {
        &self.databases
    }

    /// The table list load state for one database/schema pair, when it was requested before.
    pub fn tables(
        &self,
        database: Option<&str>,
        schema: Option<&str>,
    ) -> Option<&Loadable<Vec<TableRef>>> {
        self.tables
            .get(&(database.map(str::to_string), schema.map(str::to_string)))
    }

    /// The column list load state of one relation, when it was requested before.
    pub fn columns(&self, key: &TableKey) -> Option<&Loadable<Vec<ColumnMeta>>> {
        self.columns.get(key)
    }

    /// The routine list load state of one database, when it was requested before.
    pub fn routines(&self, database: Option<&str>) -> Option<&Loadable<Vec<RoutineRef>>> {
        self.routines.get(&database.map(str::to_string))
    }

    /// The sequence list load state of one database, when it was requested before.
    pub fn sequences(&self, database: Option<&str>) -> Option<&Loadable<Vec<SequenceRef>>> {
        self.sequences.get(&database.map(str::to_string))
    }

    /// The detailed metadata load state of one relation, when it was requested before.
    pub fn details(&self, key: &TableKey) -> Option<&Loadable<Arc<ObjectDetails>>> {
        self.details.get(key)
    }

    /// The root resource list load state.
    pub fn resource_roots(&self) -> &Loadable<Vec<ResourceSummary>> {
        &self.resources.roots
    }

    /// The resource list load state of one namespace/kind pair, when it was requested before.
    pub fn resource_children(
        &self,
        namespace: &str,
        kind: &ResourceKind,
    ) -> Option<&Loadable<Vec<ResourceSummary>>> {
        self.resources.children(namespace, kind)
    }

    /// The administration object list load state of one database/kind pair, when it was
    /// requested before.
    pub fn admin_objects(
        &self,
        database: Option<&str>,
        kind: AdminObjectKind,
    ) -> Option<&Loadable<Arc<AdminObjectList>>> {
        self.admin_objects
            .get(&(database.map(str::to_string), kind))
    }

    /// Every successfully loaded relation of one database, deduplicated and sorted.
    ///
    /// Several schemas of one database can hold a relation with the same name; the completion
    /// popup only needs one candidate per `(schema, name)` pair.
    pub fn tables_in_database(&self, database: &str) -> Vec<TableRef> {
        let mut seen = HashSet::new();
        let mut tables = Vec::new();
        for ((entry_database, _), entry) in &self.tables {
            if entry_database.as_deref() != Some(database) {
                continue;
            }
            for table in entry.data().into_iter().flatten() {
                if seen.insert((table.schema.clone(), table.name.clone())) {
                    tables.push(table.clone());
                }
            }
        }
        tables.sort_by(|left, right| {
            let left_schema = left.schema.as_deref().unwrap_or("");
            let right_schema = right.schema.as_deref().unwrap_or("");
            left_schema
                .to_lowercase()
                .cmp(&right_schema.to_lowercase())
                .then_with(|| left_schema.cmp(right_schema))
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
                .then_with(|| left.name.cmp(&right.name))
        });
        tables
    }

    /// Drops every loaded and in-flight entry.
    pub fn clear(&mut self) {
        self.databases = Loadable::NotLoaded;
        self.tables.clear();
        self.columns.clear();
        self.routines.clear();
        self.sequences.clear();
        self.details.clear();
        self.resources.clear();
        self.admin_objects.clear();
    }

    /// Drops the entries belonging to `scope`, including everything stored below it.
    pub fn clear_scope(&mut self, scope: &CatalogScope) {
        match scope {
            CatalogScope::All => self.clear(),
            CatalogScope::Databases => {
                self.databases = Loadable::NotLoaded;
                self.tables.clear();
                self.columns.clear();
                self.routines.clear();
                self.sequences.clear();
                self.details.clear();
                self.admin_objects
                    .retain(|(database, _), _| database.is_none());
            }
            CatalogScope::Tables { database, schema } => {
                self.tables.remove(&(database.clone(), schema.clone()));
                self.routines.remove(database);
                self.sequences.remove(database);
                self.columns.retain(|key, _| {
                    key.database != *database || (schema.is_some() && key.schema != *schema)
                });
                self.details.retain(|key, _| {
                    key.database != *database || (schema.is_some() && key.schema != *schema)
                });
                if let Some(database) = database {
                    self.admin_objects.retain(|(entry_database, _), _| {
                        entry_database.as_deref() != Some(database.as_str())
                    });
                }
            }
            CatalogScope::Columns(key) => {
                self.columns.remove(key);
            }
            CatalogScope::Routines { database } => {
                self.routines.remove(database);
            }
            CatalogScope::Sequences { database } => {
                self.sequences.remove(database);
            }
            CatalogScope::Details(key) => {
                self.details.remove(key);
                self.columns.remove(key);
            }
            CatalogScope::ResourceRoots => {
                self.resources.clear();
            }
            CatalogScope::ResourceKind { namespace, kind } => {
                self.resources
                    .children
                    .remove(&(namespace.clone(), kind.clone()));
            }
            CatalogScope::AdminObjects { database, kind } => {
                self.admin_objects.remove(&(database.clone(), *kind));
            }
        }
    }
}

/// Events raised by [`ConnectionManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionEvent {
    /// The connection status of a session changed.
    StateChanged(Uuid),
    /// Part of a session's catalog was invalidated or reloaded.
    CatalogChanged(Uuid, CatalogScope),
    /// A connection attempt was refused because the SSH bastion presented an unknown host key.
    HostKeyUnknown {
        /// Profile whose connection attempt was refused.
        profile_id: Uuid,
        /// Database of the refused secondary session, or `None` for the primary session.
        database: Option<String>,
        /// Exact host key that must be verified by the user.
        host_key: SshHostKey,
    },
}

/// Connection status of one session, as shown in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionStatus {
    /// No connection is open and none is being opened.
    Idle,
    /// A connection attempt is in flight.
    Connecting,
    /// The session holds a live connection.
    Ready,
    /// The last attempt failed with the given message.
    Failed(String),
}

/// State of the provider behind one session.
#[derive(Default)]
enum SessionState {
    /// Nothing is connected.
    #[default]
    Idle,
    /// A connection attempt for `generation` is in flight.
    Connecting {
        /// Attempt this state belongs to.
        generation: u64,
    },
    /// A live connection, with the SQL capability when the provider has one.
    Ready {
        /// Live provider handle.
        connection: Arc<dyn ConnectionProvider>,
        /// SQL capability of the provider, when implemented.
        sql: Option<Arc<dyn SqlProvider>>,
    },
    /// The last attempt failed.
    Failed(String),
}

/// Everything the manager knows about one connection profile.
#[derive(Default)]
struct Session {
    state: SessionState,
    generation: u64,
    catalog: Catalog,
    leases: usize,
    /// Database the primary session connects to, once it was resolved from the profile.
    primary_database: Option<String>,
    /// Sessions of the databases other than [`Self::primary_database`], keyed by name.
    db_sessions: HashMap<String, DbSession>,
}

/// One lazily opened session for a database the profile does not open on.
#[derive(Default)]
struct DbSession {
    state: SessionState,
    generation: u64,
}

impl Session {
    /// Whether the primary session and every secondary database session are idle.
    fn is_idle(&self) -> bool {
        matches!(self.state, SessionState::Idle)
            && self
                .db_sessions
                .values()
                .all(|db_session| matches!(db_session.state, SessionState::Idle))
    }
}

/// Which session of a connection a catalog load runs against.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionSlot {
    /// The session of the database the profile connects to.
    Primary,
    /// The session of one other database.
    Database(String),
}

impl SessionSlot {
    /// The session this slot refers to, when it exists.
    fn state<'a>(&self, session: &'a Session) -> Option<&'a SessionState> {
        match self {
            Self::Primary => Some(&session.state),
            Self::Database(database) => session.db_sessions.get(database).map(|db| &db.state),
        }
    }

    /// The generation of the session this slot refers to, when it exists.
    fn generation(&self, session: &Session) -> Option<u64> {
        match self {
            Self::Primary => Some(session.generation),
            Self::Database(database) => session.db_sessions.get(database).map(|db| db.generation),
        }
    }
}

/// The session slot that serves `database` for `session`.
fn slot_for_database(session: &Session, database: Option<&str>) -> SessionSlot {
    match database {
        None => SessionSlot::Primary,
        Some(database) if session.primary_database.as_deref() == Some(database) => {
            SessionSlot::Primary
        }
        Some(database) => SessionSlot::Database(database.to_string()),
    }
}

/// The status the UI shows for one session state.
fn status_of(state: &SessionState) -> ConnectionStatus {
    match state {
        SessionState::Idle => ConnectionStatus::Idle,
        SessionState::Connecting { .. } => ConnectionStatus::Connecting,
        SessionState::Ready { .. } => ConnectionStatus::Ready,
        SessionState::Failed(message) => ConnectionStatus::Failed(message.clone()),
    }
}

/// The SQL capability of one session state.
fn sql_of(state: &SessionState) -> Option<Arc<dyn SqlProvider>> {
    match state {
        SessionState::Ready { sql, .. } => sql.clone(),
        SessionState::Idle | SessionState::Connecting { .. } | SessionState::Failed(_) => None,
    }
}

/// The SQL administration capability of one session state.
fn admin_of(state: &SessionState) -> Option<Arc<dyn SqlAdminProvider>> {
    match state {
        SessionState::Ready { connection, .. } => connection.clone().as_sql_admin(),
        SessionState::Idle | SessionState::Connecting { .. } | SessionState::Failed(_) => None,
    }
}

/// Owns the connection sessions of every profile the UI has opened.
pub struct ConnectionManager {
    profiles: Entity<ProfilesModel>,
    sessions: HashMap<Uuid, Session>,
}

impl EventEmitter<ConnectionEvent> for ConnectionManager {}

impl ConnectionManager {
    /// Creates an empty manager over the profile list it resolves connections from.
    pub fn new(profiles: Entity<ProfilesModel>) -> Self {
        Self {
            profiles,
            sessions: HashMap::new(),
        }
    }

    /// Current connection status of `id`.
    pub fn status(&self, id: Uuid) -> ConnectionStatus {
        match self.sessions.get(&id) {
            None => ConnectionStatus::Idle,
            Some(session) => status_of(&session.state),
        }
    }

    /// Current connection status of one database of `id`.
    ///
    /// The database the profile opens on reports the primary session; every other database has
    /// its own lazily opened session and reports [`ConnectionStatus::Idle`] until it is requested.
    pub fn database_status(&self, id: Uuid, database: &str) -> ConnectionStatus {
        let Some(session) = self.sessions.get(&id) else {
            return ConnectionStatus::Idle;
        };
        // Document providers (MongoDB) use one client/session for every database; there are no
        // secondary database sessions to consult.
        if session.catalog.supports_documents
            || matches!(
                &session.state,
                SessionState::Ready { connection, .. }
                    if connection.kind().is_document()
            )
        {
            return status_of(&session.state);
        }
        if session.primary_database.as_deref() == Some(database) {
            return status_of(&session.state);
        }
        session
            .db_sessions
            .get(database)
            .map(|db_session| status_of(&db_session.state))
            .unwrap_or(ConnectionStatus::Idle)
    }

    /// Whether `id` holds a live connection.
    pub fn is_connected(&self, id: Uuid) -> bool {
        matches!(
            self.sessions.get(&id).map(|session| &session.state),
            Some(SessionState::Ready { .. })
        )
    }

    /// Whether any session of `id` — the primary session or a secondary database session — is
    /// not idle.
    pub fn has_live_session(&self, id: Uuid) -> bool {
        self.sessions
            .get(&id)
            .is_some_and(|session| !session.is_idle())
    }

    /// Whether any connection holds a live or connecting session.
    pub fn has_live_sessions(&self) -> bool {
        self.sessions.values().any(|session| !session.is_idle())
    }

    /// Whether a connection attempt for `id` is in flight.
    pub fn is_connecting(&self, id: Uuid) -> bool {
        matches!(
            self.sessions.get(&id).map(|session| &session.state),
            Some(SessionState::Connecting { .. })
        )
    }

    /// The failure message of the last attempt for `id`, if it failed.
    pub fn last_error(&self, id: Uuid) -> Option<&str> {
        match &self.sessions.get(&id)?.state {
            SessionState::Failed(message) => Some(message),
            SessionState::Idle | SessionState::Connecting { .. } | SessionState::Ready { .. } => {
                None
            }
        }
    }

    /// The SQL capability of a ready session.
    pub fn sql(&self, id: Uuid) -> Option<Arc<dyn SqlProvider>> {
        match &self.sessions.get(&id)?.state {
            SessionState::Ready { sql, .. } => sql.clone(),
            SessionState::Idle | SessionState::Connecting { .. } | SessionState::Failed(_) => None,
        }
    }

    /// The generic resource browsing capability of a ready session.
    pub fn resources(&self, id: Uuid) -> Option<Arc<dyn ResourceProvider>> {
        match &self.sessions.get(&id)?.state {
            SessionState::Ready { connection, .. } => connection.clone().as_resources(),
            SessionState::Idle | SessionState::Connecting { .. } | SessionState::Failed(_) => None,
        }
    }

    /// The log streaming capability of a ready session.
    pub fn logs(&self, id: Uuid) -> Option<Arc<dyn LogStreamProvider>> {
        match &self.sessions.get(&id)?.state {
            SessionState::Ready { connection, .. } => connection.clone().as_logs(),
            SessionState::Idle | SessionState::Connecting { .. } | SessionState::Failed(_) => None,
        }
    }

    /// The key/value capability of a ready session.
    pub fn kv(&self, id: Uuid) -> Option<Arc<dyn KeyValueProvider>> {
        match &self.sessions.get(&id)?.state {
            SessionState::Ready { connection, .. } => connection.clone().as_kv(),
            SessionState::Idle | SessionState::Connecting { .. } | SessionState::Failed(_) => None,
        }
    }

    /// The document database capability of a ready session.
    pub fn documents(&self, id: Uuid) -> Option<Arc<dyn DocumentProvider>> {
        match &self.sessions.get(&id)?.state {
            SessionState::Ready { connection, .. } => connection.clone().as_document(),
            SessionState::Idle | SessionState::Connecting { .. } | SessionState::Failed(_) => None,
        }
    }

    pub fn kafka(&self, id: Uuid) -> Option<Arc<dyn kestrel_core::KafkaProvider>> {
        match &self.sessions.get(&id)?.state {
            SessionState::Ready { connection, .. } => connection.clone().as_kafka(),
            _ => None,
        }
    }

    /// The message queue capability of a ready session.
    pub fn queues(&self, id: Uuid) -> Option<Arc<dyn QueueProvider>> {
        match &self.sessions.get(&id)?.state {
            SessionState::Ready { connection, .. } => connection.clone().as_queue(),
            SessionState::Idle | SessionState::Connecting { .. } | SessionState::Failed(_) => None,
        }
    }

    /// The object storage capability of a ready session.
    pub fn objects(&self, id: Uuid) -> Option<Arc<dyn ObjectStorageProvider>> {
        match &self.sessions.get(&id)?.state {
            SessionState::Ready { connection, .. } => connection.clone().as_object(),
            SessionState::Idle | SessionState::Connecting { .. } | SessionState::Failed(_) => None,
        }
    }

    /// The CI/CD capability of a ready session.
    pub fn cicd(&self, id: Uuid) -> Option<Arc<dyn CiCdProvider>> {
        match &self.sessions.get(&id)?.state {
            SessionState::Ready { connection, .. } => connection.clone().as_cicd(),
            SessionState::Idle | SessionState::Connecting { .. } | SessionState::Failed(_) => None,
        }
    }

    /// Whether the live provider of `id` browses generic resources.
    pub fn has_resources(&self, id: Uuid) -> bool {
        self.resources(id).is_some()
    }

    /// The SQL capability that serves `database`.
    ///
    /// `None` asks for the database the profile opens on. A database whose own session is not
    /// ready yet has no SQL capability even when the primary session is connected: running its
    /// queries on the primary provider would silently query the wrong database.
    pub fn sql_for_database(
        &self,
        id: Uuid,
        database: Option<&str>,
    ) -> Option<Arc<dyn SqlProvider>> {
        let session = self.sessions.get(&id)?;
        let Some(database) = database else {
            return sql_of(&session.state);
        };
        if session.primary_database.as_deref() == Some(database) {
            return sql_of(&session.state);
        }
        session
            .db_sessions
            .get(database)
            .and_then(|db_session| sql_of(&db_session.state))
    }

    /// Whether `id` still serves `candidate` through its primary session or any secondary
    /// database session.
    pub fn has_sql_provider(&self, id: Uuid, candidate: &Arc<dyn SqlProvider>) -> bool {
        let Some(session) = self.sessions.get(&id) else {
            return false;
        };
        let holds = |state: &SessionState| {
            matches!(
                state,
                SessionState::Ready { sql: Some(sql), .. } if Arc::ptr_eq(sql, candidate)
            )
        };
        holds(&session.state)
            || session
                .db_sessions
                .values()
                .any(|db_session| holds(&db_session.state))
    }

    /// The SQL administration capability that serves `database`.
    ///
    /// Mirrors [`Self::sql_for_database`]: `None` asks for the database the profile opens on, and
    /// a secondary database is always served through its own session.
    pub fn sql_admin_for_database(
        &self,
        id: Uuid,
        database: Option<&str>,
    ) -> Option<Arc<dyn SqlAdminProvider>> {
        let session = self.sessions.get(&id)?;
        let Some(database) = database else {
            return admin_of(&session.state);
        };
        if session.primary_database.as_deref() == Some(database) {
            return admin_of(&session.state);
        }
        session
            .db_sessions
            .get(database)
            .and_then(|db_session| admin_of(&db_session.state))
    }

    /// The database the primary session of `id` serves, once it was resolved.
    pub fn primary_database(&self, id: Uuid) -> Option<&str> {
        self.sessions.get(&id)?.primary_database.as_deref()
    }

    /// The live provider of a ready session.
    pub fn connection(&self, id: Uuid) -> Option<Arc<dyn ConnectionProvider>> {
        match &self.sessions.get(&id)?.state {
            SessionState::Ready { connection, .. } => Some(connection.clone()),
            SessionState::Idle | SessionState::Connecting { .. } | SessionState::Failed(_) => None,
        }
    }

    /// The catalog of `id`, loaded or not.
    pub fn catalog(&self, id: Uuid) -> Option<&Catalog> {
        self.sessions.get(&id).map(|session| &session.catalog)
    }

    /// Records that a view started using `id`'s connection.
    pub fn add_lease(&mut self, id: Uuid) {
        let session = self.sessions.entry(id).or_default();
        session.leases = session.leases.saturating_add(1);
    }

    /// Records that a view stopped using `id`'s connection.
    pub fn release_lease(&mut self, id: Uuid) {
        if let Some(session) = self.sessions.get_mut(&id) {
            session.leases = session.leases.saturating_sub(1);
        }
    }

    /// Number of leases currently held on `id`.
    pub fn lease_count(&self, id: Uuid) -> usize {
        self.sessions.get(&id).map_or(0, |session| session.leases)
    }

    /// Opens a connection for `id` unless one is already open or being opened.
    ///
    /// A missing profile fails the session instead of retrying; any later call (for example
    /// [`Self::refresh`] with [`CatalogScope::All`]) tries again once the profile is back.
    pub fn ensure_connected(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if self.is_connecting(id) || self.is_connected(id) {
            return;
        }

        let profile = self.profiles.read(cx).profile(id).cloned();
        let Some(profile) = profile else {
            let session = self.sessions.entry(id).or_default();
            session.state = SessionState::Failed("Connection profile no longer exists".to_string());
            cx.emit(ConnectionEvent::StateChanged(id));
            cx.notify();
            return;
        };

        self.remember_primary_database(id, &profile);

        let session = self.sessions.entry(id).or_default();
        session.generation = session.generation.wrapping_add(1);
        let generation = session.generation;
        session.state = SessionState::Connecting { generation };

        cx.emit(ConnectionEvent::StateChanged(id));
        cx.notify();

        let providers = AppServices::global(cx).providers.clone();
        let secrets = AppServices::global(cx).secrets.clone();
        let attempt = runtime::spawn_io(
            cx,
            async move { providers.connect(&profile, secrets).await },
        );

        cx.spawn(async move |this, cx| {
            let result = attempt.await;
            let _ = this.update(cx, |this, cx| {
                this.finish_connect(id, generation, result, cx)
            });
        })
        .detach();
    }

    /// Opens a session for `database` unless the primary session already serves it or a session
    /// for it is already open or being opened.
    ///
    /// Expanding `score_rp` below a profile whose connection opens on `postgres` connects to
    /// `score_rp` on demand; the database the profile opens on keeps using the primary session.
    pub fn ensure_database_connected(
        &mut self,
        id: Uuid,
        database: String,
        cx: &mut Context<Self>,
    ) {
        let profile = self.profiles.read(cx).profile(id).cloned();
        let Some(profile) = profile else {
            let session = self.sessions.entry(id).or_default();
            session.state = SessionState::Failed("Connection profile no longer exists".to_string());
            cx.emit(ConnectionEvent::StateChanged(id));
            cx.notify();
            return;
        };

        let catalog = self.sessions.get(&id).map(|session| &session.catalog);
        // Document providers (MongoDB) serve all databases through the primary client/session.
        if profile.kind.is_document()
            || catalog.is_some_and(|catalog| catalog.supports_documents)
            || is_primary_database(&profile, catalog, &database)
        {
            self.ensure_connected(id, cx);
            return;
        }

        self.remember_primary_database(id, &profile);
        self.connect_database(id, profile, database, cx);
    }

    /// Records the database the primary session of `id` serves.
    fn remember_primary_database(&mut self, id: Uuid, profile: &ConnectionProfile) {
        let databases = self
            .sessions
            .get(&id)
            .and_then(|session| session.catalog.databases().data())
            .map(Vec::as_slice);
        let resolved = resolved_primary_database(profile, databases);
        let session = self.sessions.entry(id).or_default();
        session.primary_database = resolved;
    }

    /// Starts the secondary session of `database`.
    fn connect_database(
        &mut self,
        id: Uuid,
        mut profile: ConnectionProfile,
        database: String,
        cx: &mut Context<Self>,
    ) {
        profile.database = Some(database.clone());

        let session = self.sessions.entry(id).or_default();
        let db_session = session.db_sessions.entry(database.clone()).or_default();
        if matches!(
            db_session.state,
            SessionState::Connecting { .. } | SessionState::Ready { .. }
        ) {
            return;
        }
        db_session.generation = db_session.generation.wrapping_add(1);
        let generation = db_session.generation;
        db_session.state = SessionState::Connecting { generation };

        cx.emit(ConnectionEvent::StateChanged(id));
        cx.notify();

        let providers = AppServices::global(cx).providers.clone();
        let secrets = AppServices::global(cx).secrets.clone();
        let attempt = runtime::spawn_io(
            cx,
            async move { providers.connect(&profile, secrets).await },
        );

        cx.spawn(async move |this, cx| {
            let result = attempt.await;
            let _ = this.update(cx, |this, cx| {
                this.finish_database_connect(id, &database, generation, result, cx)
            });
        })
        .detach();
    }

    /// Applies the result of a secondary connect attempt.
    fn finish_database_connect(
        &mut self,
        id: Uuid,
        database: &str,
        generation: u64,
        result: CoreResult<Arc<dyn ConnectionProvider>>,
        cx: &mut Context<Self>,
    ) {
        // The attempt is only current while the secondary session still connects for exactly the
        // same generation. A disconnect or a profile removal in the meantime drops the entry, so
        // a late connection is released instead of being installed.
        let is_current = self
            .sessions
            .get(&id)
            .and_then(|session| session.db_sessions.get(database))
            .is_some_and(|db_session| {
                let SessionState::Connecting { generation: active } = &db_session.state else {
                    return false;
                };
                db_session.generation == generation && *active == generation
            });

        match result {
            Ok(connection) => {
                if !is_current {
                    Self::release_connection(connection, cx).detach();
                    return;
                }
                let sql = connection.clone().as_sql();
                if let Some(db_session) = self
                    .sessions
                    .get_mut(&id)
                    .and_then(|session| session.db_sessions.get_mut(database))
                {
                    db_session.state = SessionState::Ready { connection, sql };
                }
                cx.emit(ConnectionEvent::StateChanged(id));
                cx.notify();
            }
            Err(err) => {
                if !is_current {
                    return;
                }
                let host_key_unknown = match &err {
                    CoreError::SshHostKeyUnknown(host_key) => Some((**host_key).clone()),
                    _ => None,
                };
                if let Some(db_session) = self
                    .sessions
                    .get_mut(&id)
                    .and_then(|session| session.db_sessions.get_mut(database))
                {
                    db_session.state = SessionState::Failed(err.to_string());
                }
                cx.emit(ConnectionEvent::StateChanged(id));
                if let Some(host_key) = host_key_unknown {
                    cx.emit(ConnectionEvent::HostKeyUnknown {
                        profile_id: id,
                        database: Some(database.to_string()),
                        host_key,
                    });
                }
                cx.notify();
            }
        }
    }

    /// Loads the database list of a ready session once.
    pub fn load_databases(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if let Some(documents) = self.documents(id) {
            let Some(session) = self.sessions.get_mut(&id) else {
                return;
            };
            if !needs_load(&session.catalog.databases) {
                return;
            }
            let generation = session.generation;
            session.catalog.databases = Loadable::Loading;
            cx.notify();

            let task = runtime::spawn_io(cx, async move { documents.list_databases().await });
            cx.spawn(async move |this, cx| {
                let result = task.await;
                let _ = this.update(cx, |this, cx| {
                    let Some(session) = this.sessions.get_mut(&id) else {
                        return;
                    };
                    if session.generation != generation || !session.catalog.databases.is_loading() {
                        return;
                    }
                    session.catalog.databases = match result {
                        Ok(databases) => Loadable::Loaded(databases, Instant::now()),
                        Err(err) => Loadable::Failed(err.to_string()),
                    };
                    cx.emit(ConnectionEvent::CatalogChanged(id, CatalogScope::Databases));
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        let Some((sql, generation)) = self.any_sql_handle(id) else {
            return;
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        if !needs_load(&session.catalog.databases) {
            return;
        }
        session.catalog.databases = Loadable::Loading;
        cx.notify();

        let task = runtime::spawn_io(cx, async move { sql.list_databases().await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(session) = this.sessions.get_mut(&id) else {
                    return;
                };
                if session.generation != generation || !session.catalog.databases.is_loading() {
                    return;
                }
                session.catalog.databases = match result {
                    Ok(databases) => Loadable::Loaded(databases, Instant::now()),
                    Err(err) => Loadable::Failed(err.to_string()),
                };
                cx.emit(ConnectionEvent::CatalogChanged(id, CatalogScope::Databases));
                cx.notify();
            });
        })
        .detach();
    }

    /// Loads the table list of one database/schema pair once.
    ///
    /// The list is read through the session of `database`: a database the profile does not open
    /// on has its own provider, and asking the primary provider would list the wrong database.
    pub fn load_tables(
        &mut self,
        id: Uuid,
        database: Option<String>,
        schema: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let key = (database.clone(), schema.clone());
        // Check the entry before touching the session: a failed list must not trigger a reconnect
        // or another load from an event-driven reload.
        if self
            .sessions
            .get(&id)
            .and_then(|session| session.catalog.tables.get(&key))
            .is_some_and(|entry| !needs_load(entry))
        {
            return;
        }
        let documents = self.documents(id);
        let supports_documents = documents.is_some()
            || self
                .sessions
                .get(&id)
                .is_some_and(|session| session.catalog.supports_documents)
            || self
                .profiles
                .read(cx)
                .profile(id)
                .is_some_and(|profile| profile.kind.is_document());
        if supports_documents {
            // MongoDB serves every database from the primary client/session; never fall through to
            // opening a secondary SQL session for it.
            let Some(doc_provider) = documents else {
                return;
            };
            let Some(database) = database.filter(|database| !database.is_empty()) else {
                return;
            };
            let Some(session) = self.sessions.get_mut(&id) else {
                return;
            };
            let generation = session.generation;
            session
                .catalog
                .tables
                .insert(key.clone(), Loadable::Loading);
            cx.notify();

            let query_database = database.clone();
            let task = runtime::spawn_io(cx, async move {
                doc_provider
                    .list_collections(&query_database)
                    .await
                    .map(|collections| {
                        collections
                            .into_iter()
                            .map(|collection| TableRef {
                                schema: None,
                                name: collection.name,
                                kind: match collection.collection_type {
                                    CollectionType::Collection => "collection".to_string(),
                                    CollectionType::View => "view".to_string(),
                                    CollectionType::TimeSeries => "timeseries".to_string(),
                                    CollectionType::Other(other) => other,
                                },
                                row_estimate: collection.doc_count_estimate,
                            })
                            .collect::<Vec<_>>()
                    })
            });
            cx.spawn(async move |this, cx| {
                let result = task.await;
                let _ = this.update(cx, |this, cx| {
                    let Some(session) = this.sessions.get_mut(&id) else {
                        return;
                    };
                    if session.generation != generation {
                        return;
                    }
                    let Some(entry) = session.catalog.tables.get_mut(&key) else {
                        return;
                    };
                    if !entry.is_loading() {
                        return;
                    }
                    *entry = match result {
                        Ok(tables) => Loadable::Loaded(tables, Instant::now()),
                        Err(err) => Loadable::Failed(err.to_string()),
                    };
                    cx.emit(ConnectionEvent::CatalogChanged(
                        id,
                        CatalogScope::Tables {
                            database: Some(database),
                            schema: None,
                        },
                    ));
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        let Some((slot, sql, generation)) = self.sql_slot(id, database.as_deref()) else {
            self.connect_missing_database(id, database, cx);
            return;
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session
            .catalog
            .tables
            .insert(key.clone(), Loadable::Loading);
        cx.notify();

        let query_schema = schema.clone();
        let task = runtime::spawn_io(
            cx,
            async move { sql.list_tables(query_schema.as_deref()).await },
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(session) = this.sessions.get_mut(&id) else {
                    return;
                };
                if slot.generation(session) != Some(generation) {
                    return;
                }
                let Some(entry) = session.catalog.tables.get_mut(&key) else {
                    return;
                };
                if !entry.is_loading() {
                    return;
                }
                *entry = match result {
                    Ok(tables) => Loadable::Loaded(tables, Instant::now()),
                    Err(err) => Loadable::Failed(err.to_string()),
                };
                cx.emit(ConnectionEvent::CatalogChanged(
                    id,
                    CatalogScope::Tables { database, schema },
                ));
                cx.notify();
            });
        })
        .detach();
    }

    /// Loads the column list of one relation once.
    ///
    /// The relation is described through the session of `database`, so the columns come from the
    /// relation the explorer actually shows.
    pub fn load_columns(
        &mut self,
        id: Uuid,
        database: Option<String>,
        table: TableRef,
        cx: &mut Context<Self>,
    ) {
        let key = TableKey::from_ref(database.clone(), &table);
        // As in `load_tables`: a failed description keeps its error instead of reconnecting or
        // reloading when a catalog event arrives.
        if self
            .sessions
            .get(&id)
            .and_then(|session| session.catalog.columns.get(&key))
            .is_some_and(|entry| !needs_load(entry))
        {
            return;
        }
        let Some((slot, sql, generation)) = self.sql_slot(id, database.as_deref()) else {
            self.connect_missing_database(id, database, cx);
            return;
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session
            .catalog
            .columns
            .insert(key.clone(), Loadable::Loading);
        cx.notify();

        let task = runtime::spawn_io(cx, async move { sql.describe_table(&table).await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(session) = this.sessions.get_mut(&id) else {
                    return;
                };
                if slot.generation(session) != Some(generation) {
                    return;
                }
                let Some(entry) = session.catalog.columns.get_mut(&key) else {
                    return;
                };
                if !entry.is_loading() {
                    return;
                }
                *entry = match result {
                    Ok(columns) => Loadable::Loaded(columns, Instant::now()),
                    Err(err) => Loadable::Failed(err.to_string()),
                };
                cx.emit(ConnectionEvent::CatalogChanged(
                    id,
                    CatalogScope::Columns(key),
                ));
                cx.notify();
            });
        })
        .detach();
    }

    /// Loads the routine list of one database once.
    pub fn load_routines(&mut self, id: Uuid, database: Option<String>, cx: &mut Context<Self>) {
        if self
            .sessions
            .get(&id)
            .and_then(|session| session.catalog.routines.get(&database))
            .is_some_and(|entry| !needs_load(entry))
        {
            return;
        }
        let Some((slot, sql, generation)) = self.sql_slot(id, database.as_deref()) else {
            self.connect_missing_database(id, database, cx);
            return;
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session
            .catalog
            .routines
            .insert(database.clone(), Loadable::Loading);
        cx.notify();

        let task = runtime::spawn_io(cx, async move { sql.list_routines(None).await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(session) = this.sessions.get_mut(&id) else {
                    return;
                };
                if slot.generation(session) != Some(generation) {
                    return;
                }
                if !session
                    .catalog
                    .routines
                    .get(&database)
                    .is_some_and(Loadable::is_loading)
                {
                    return;
                }
                let next = match result {
                    Ok(routines) => Loadable::Loaded(routines, Instant::now()),
                    Err(CoreError::Unsupported(_)) => Loadable::Loaded(Vec::new(), Instant::now()),
                    Err(err) => Loadable::Failed(err.to_string()),
                };
                session.catalog.routines.insert(database.clone(), next);
                cx.emit(ConnectionEvent::CatalogChanged(
                    id,
                    CatalogScope::Routines {
                        database: database.clone(),
                    },
                ));
                cx.notify();
            });
        })
        .detach();
    }

    /// Loads the sequence list of one database once.
    pub fn load_sequences(&mut self, id: Uuid, database: Option<String>, cx: &mut Context<Self>) {
        if self
            .sessions
            .get(&id)
            .and_then(|session| session.catalog.sequences.get(&database))
            .is_some_and(|entry| !needs_load(entry))
        {
            return;
        }
        let Some((slot, sql, generation)) = self.sql_slot(id, database.as_deref()) else {
            self.connect_missing_database(id, database, cx);
            return;
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session
            .catalog
            .sequences
            .insert(database.clone(), Loadable::Loading);
        cx.notify();

        let task = runtime::spawn_io(cx, async move { sql.list_sequences(None).await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(session) = this.sessions.get_mut(&id) else {
                    return;
                };
                if slot.generation(session) != Some(generation) {
                    return;
                }
                if !session
                    .catalog
                    .sequences
                    .get(&database)
                    .is_some_and(Loadable::is_loading)
                {
                    return;
                }
                let next = match result {
                    Ok(sequences) => Loadable::Loaded(sequences, Instant::now()),
                    Err(CoreError::Unsupported(_)) => Loadable::Loaded(Vec::new(), Instant::now()),
                    Err(err) => Loadable::Failed(err.to_string()),
                };
                session.catalog.sequences.insert(database.clone(), next);
                cx.emit(ConnectionEvent::CatalogChanged(
                    id,
                    CatalogScope::Sequences {
                        database: database.clone(),
                    },
                ));
                cx.notify();
            });
        })
        .detach();
    }

    /// Loads one administration object list once.
    pub fn load_admin_objects(
        &mut self,
        id: Uuid,
        database: Option<String>,
        kind: AdminObjectKind,
        cx: &mut Context<Self>,
    ) {
        let key = (database.clone(), kind);
        if self
            .sessions
            .get(&id)
            .and_then(|session| session.catalog.admin_objects.get(&key))
            .is_some_and(|entry| !needs_load(entry))
        {
            return;
        }
        let Some((admin, generation)) = self.admin_slot(id, database.as_deref()) else {
            self.connect_missing_database(id, database, cx);
            return;
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session
            .catalog
            .admin_objects
            .insert(key.clone(), Loadable::Loading);
        cx.notify();

        let task = runtime::spawn_io(cx, async move { admin.list_admin_objects(kind).await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(session) = this.sessions.get_mut(&id) else {
                    return;
                };
                if slot_for_database(session, database.as_deref()).generation(session)
                    != Some(generation)
                {
                    return;
                }
                let Some(entry) = session.catalog.admin_objects.get_mut(&key) else {
                    return;
                };
                if !entry.is_loading() {
                    return;
                }
                *entry = match result {
                    Ok(list) => Loadable::Loaded(Arc::new(list), Instant::now()),
                    Err(CoreError::Unsupported(_)) => Loadable::Loaded(
                        Arc::new(AdminObjectList {
                            objects: Vec::new(),
                            partial: false,
                        }),
                        Instant::now(),
                    ),
                    Err(err) => Loadable::Failed(err.to_string()),
                };
                cx.emit(ConnectionEvent::CatalogChanged(
                    id,
                    CatalogScope::AdminObjects { database, kind },
                ));
                cx.notify();
            });
        })
        .detach();
    }

    /// Loads the detailed metadata of one relation once.
    pub fn load_details(
        &mut self,
        id: Uuid,
        database: Option<String>,
        table: TableRef,
        cx: &mut Context<Self>,
    ) {
        let key = TableKey::from_ref(database.clone(), &table);
        if self
            .sessions
            .get(&id)
            .and_then(|session| session.catalog.details.get(&key))
            .is_some_and(|entry| !needs_load(entry))
        {
            return;
        }
        let documents = self.documents(id);
        let supports_documents = documents.is_some()
            || self
                .sessions
                .get(&id)
                .is_some_and(|session| session.catalog.supports_documents)
            || self
                .profiles
                .read(cx)
                .profile(id)
                .is_some_and(|profile| profile.kind.is_document());
        if supports_documents {
            // MongoDB collection metadata comes from the primary document session; never fall
            // through to opening a secondary SQL session for it.
            let Some(doc_provider) = documents else {
                return;
            };
            let Some(database) = database.clone().filter(|database| !database.is_empty()) else {
                return;
            };
            let Some(session) = self.sessions.get_mut(&id) else {
                return;
            };
            let generation = session.generation;
            session
                .catalog
                .details
                .insert(key.clone(), Loadable::Loading);
            cx.notify();

            let query_database = database.clone();
            let query_collection = table.name.clone();
            let table_schema = table.schema.clone().unwrap_or_default();
            let table_name = table.name.clone();
            let table_kind = table.kind.clone();
            let table_row_estimate = table.row_estimate;
            let task = runtime::spawn_io(cx, async move {
                match doc_provider
                    .list_indexes(&query_database, &query_collection)
                    .await
                {
                    Ok(indexes) => Ok(Arc::new(ObjectDetails {
                        schema: table_schema,
                        name: table_name,
                        kind: table_kind,
                        columns: Vec::new(),
                        indexes: indexes
                            .into_iter()
                            .map(|index| ObjectIndex {
                                name: index.name.clone(),
                                columns: index
                                    .keys
                                    .iter()
                                    .map(|(key, direction)| format!("{key} ({direction})"))
                                    .collect(),
                                unique: index.unique,
                                primary: index.name == "_id_",
                                included: Vec::new(),
                            })
                            .collect(),
                        foreign_keys: Vec::new(),
                        referenced_by: Vec::new(),
                        row_estimate: table_row_estimate,
                        triggers: Vec::new(),
                    })),
                    Err(err) => Err(err),
                }
            });
            cx.spawn(async move |this, cx| {
                let result = task.await;
                let _ = this.update(cx, |this, cx| {
                    let Some(session) = this.sessions.get_mut(&id) else {
                        return;
                    };
                    if session.generation != generation {
                        return;
                    }
                    if !session
                        .catalog
                        .details
                        .get(&key)
                        .is_some_and(Loadable::is_loading)
                    {
                        return;
                    }
                    match result {
                        Ok(details) => {
                            session
                                .catalog
                                .columns
                                .insert(key.clone(), Loadable::Loaded(Vec::new(), Instant::now()));
                            session
                                .catalog
                                .details
                                .insert(key.clone(), Loadable::Loaded(details, Instant::now()));
                        }
                        Err(err) => {
                            session
                                .catalog
                                .details
                                .insert(key.clone(), Loadable::Failed(err.to_string()));
                        }
                    }
                    cx.emit(ConnectionEvent::CatalogChanged(
                        id,
                        CatalogScope::Details(key),
                    ));
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        let Some((slot, sql, generation)) = self.sql_slot(id, database.as_deref()) else {
            self.connect_missing_database(id, database, cx);
            return;
        };
        let dialect = match self
            .profiles
            .read(cx)
            .profile(id)
            .map(|profile| profile.kind)
        {
            Some(ServiceKind::Mssql) => Dialect::TSql,
            Some(ServiceKind::MySql) => Dialect::MySql,
            _ => Dialect::Postgres,
        };
        let quoted = crate::panels::sql_panel::quote_object_parts(
            table.schema.as_deref().unwrap_or(""),
            &table.name,
            dialect,
        );
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session
            .catalog
            .details
            .insert(key.clone(), Loadable::Loading);
        cx.notify();

        let task = runtime::spawn_io(cx, async move {
            match sql.describe_object(&quoted).await {
                Ok(details) => Ok(Arc::new(details)),
                Err(CoreError::Unsupported(_)) => {
                    let columns = sql.describe_table(&table).await?;
                    Ok(Arc::new(ObjectDetails {
                        schema: table.schema.clone().unwrap_or_default(),
                        name: table.name.clone(),
                        kind: table.kind.clone(),
                        columns: columns
                            .into_iter()
                            .map(|column| ObjectColumn {
                                name: column.name,
                                sql_type: column.type_name.unwrap_or_default(),
                                nullable: column.nullable.unwrap_or(true),
                                default: None,
                                identity: false,
                                is_pk: false,
                            })
                            .collect(),
                        indexes: Vec::new(),
                        foreign_keys: Vec::new(),
                        referenced_by: Vec::new(),
                        row_estimate: table.row_estimate,
                        triggers: Vec::new(),
                    }))
                }
                Err(err) => Err(err),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(session) = this.sessions.get_mut(&id) else {
                    return;
                };
                if slot.generation(session) != Some(generation) {
                    return;
                }
                if !session
                    .catalog
                    .details
                    .get(&key)
                    .is_some_and(Loadable::is_loading)
                {
                    return;
                }
                match result {
                    Ok(details) => {
                        let columns = details
                            .columns
                            .iter()
                            .map(|column| ColumnMeta {
                                name: column.name.clone(),
                                type_name: (!column.sql_type.is_empty())
                                    .then(|| column.sql_type.clone()),
                                nullable: Some(column.nullable),
                            })
                            .collect();
                        session
                            .catalog
                            .columns
                            .insert(key.clone(), Loadable::Loaded(columns, Instant::now()));
                        session
                            .catalog
                            .details
                            .insert(key.clone(), Loadable::Loaded(details, Instant::now()));
                    }
                    Err(err) => {
                        session
                            .catalog
                            .details
                            .insert(key.clone(), Loadable::Failed(err.to_string()));
                    }
                }
                cx.emit(ConnectionEvent::CatalogChanged(
                    id,
                    CatalogScope::Details(key),
                ));
                cx.notify();
            });
        })
        .detach();
    }

    /// Loads the root resource list of a ready session once.
    ///
    /// Providers expose the roots through [`ResourceProvider::root_kinds`]; every root is listed
    /// with an empty namespace and flattened into one list, so the UI renders a single
    /// `Namespaces` folder for Kubernetes and keeps the door open for more root kinds.
    pub fn load_resource_roots(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let Some((resources, generation)) = self.resource_handle(id) else {
            return;
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        if !needs_load(&session.catalog.resources.roots) {
            return;
        }
        session.catalog.resources.roots = Loadable::Loading;
        cx.notify();

        let task = runtime::spawn_io(cx, async move {
            let kinds = resources.root_kinds().to_vec();
            let mut summaries = Vec::new();
            for kind in kinds {
                summaries.extend(resources.list(&kind, None).await?);
            }
            Ok::<_, kestrel_core::CoreError>(summaries)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(session) = this.sessions.get_mut(&id) else {
                    return;
                };
                if session.generation != generation || !session.catalog.resources.roots.is_loading()
                {
                    return;
                }
                session.catalog.resources.roots = match result {
                    Ok(resources) => Loadable::Loaded(resources, Instant::now()),
                    Err(err) => Loadable::Failed(err.to_string()),
                };
                cx.emit(ConnectionEvent::CatalogChanged(
                    id,
                    CatalogScope::ResourceRoots,
                ));
                cx.notify();
            });
        })
        .detach();
    }

    /// Loads one namespace's resources of `kind` once.
    pub fn load_resources(
        &mut self,
        id: Uuid,
        namespace: String,
        kind: ResourceKind,
        cx: &mut Context<Self>,
    ) {
        let Some((resources, generation)) = self.resource_handle(id) else {
            return;
        };
        let key = (namespace.clone(), kind.clone());
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        if session
            .catalog
            .resources
            .children
            .get(&key)
            .is_some_and(|entry| !needs_load(entry))
        {
            return;
        }
        session
            .catalog
            .resources
            .children
            .insert(key.clone(), Loadable::Loading);
        cx.notify();

        let query_kind = kind.clone();
        let query_namespace = namespace.clone();
        let task = runtime::spawn_io(cx, async move {
            resources.list(&query_kind, Some(&query_namespace)).await
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(session) = this.sessions.get_mut(&id) else {
                    return;
                };
                if session.generation != generation {
                    return;
                }
                let Some(entry) = session.catalog.resources.children.get_mut(&key) else {
                    return;
                };
                if !entry.is_loading() {
                    return;
                }
                *entry = match result {
                    Ok(resources) => Loadable::Loaded(resources, Instant::now()),
                    Err(err) => Loadable::Failed(err.to_string()),
                };
                cx.emit(ConnectionEvent::CatalogChanged(
                    id,
                    CatalogScope::ResourceKind {
                        namespace: namespace.clone(),
                        kind: kind.clone(),
                    },
                ));
                cx.notify();
            });
        })
        .detach();
    }

    /// Starts the session of `database` when a catalog load needs it and none is open.
    ///
    /// The primary session is never opened from a catalog load: the explorer and the panels own
    /// that connection, and a queued load must not connect a profile nobody asked for.
    fn connect_missing_database(
        &mut self,
        id: Uuid,
        database: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(database) = database else {
            return;
        };
        if self.primary_database(id) == Some(database.as_str()) {
            return;
        }
        self.ensure_database_connected(id, database, cx);
    }

    /// Invalidates `scope` and reloads it when the session is ready.
    ///
    /// Refreshing [`CatalogScope::All`] on an idle session also (re)opens the connection.
    pub fn refresh(&mut self, id: Uuid, scope: CatalogScope, cx: &mut Context<Self>) {
        if let Some(session) = self.sessions.get_mut(&id) {
            session.catalog.clear_scope(&scope);
        }

        cx.emit(ConnectionEvent::CatalogChanged(id, scope.clone()));
        cx.notify();

        if !self.is_connected(id) {
            match scope {
                CatalogScope::All => self.ensure_connected(id, cx),
                CatalogScope::Databases if self.any_sql_handle(id).is_some() => {
                    self.load_databases(id, cx);
                }
                _ => {}
            }
            return;
        }

        match scope {
            CatalogScope::All => {
                // Cluster providers have no databases; a full refresh reloads the namespace list
                // instead of leaving the resource tree empty after the catalog was cleared.
                if self.has_resources(id) {
                    self.load_resource_roots(id, cx);
                    return;
                }
                let configured_database = {
                    let profile = self.profiles.read(cx).profile(id).cloned();
                    profile.and_then(|profile| profile.database)
                };
                self.load_databases(id, cx);
                // Without a configured database the default is only known once the database
                // list has loaded; the explorer's `ensure_default_tables` loads it then, so
                // loading `None` here would only duplicate that request.
                if let Some(database) = configured_database.filter(|database| !database.is_empty())
                {
                    self.load_tables(id, Some(database), None, cx);
                }
            }
            CatalogScope::Databases => self.load_databases(id, cx),
            CatalogScope::Tables { database, schema } => {
                self.load_tables(id, database, schema, cx);
            }
            CatalogScope::Columns(key) => {
                let database = key.database.clone();
                let table = self.table_ref_for_key(id, &key);
                self.load_columns(id, database, table, cx);
            }
            CatalogScope::Routines { database } => {
                self.load_routines(id, database, cx);
            }
            CatalogScope::Sequences { database } => {
                self.load_sequences(id, database, cx);
            }
            CatalogScope::Details(key) => {
                let database = key.database.clone();
                let table = self.table_ref_for_key(id, &key);
                self.load_details(id, database, table, cx);
            }
            CatalogScope::ResourceRoots => self.load_resource_roots(id, cx),
            CatalogScope::ResourceKind { namespace, kind } => {
                self.load_resources(id, namespace, kind, cx);
            }
            CatalogScope::AdminObjects { database, kind } => {
                self.load_admin_objects(id, database, kind, cx);
            }
        }
    }

    /// Resolves the relation behind a catalog key from the loaded table list.
    fn table_ref_for_key(&self, id: Uuid, key: &TableKey) -> TableRef {
        self.sessions
            .get(&id)
            .and_then(|session| {
                session
                    .catalog
                    .tables(key.database.as_deref(), key.schema.as_deref())
            })
            .and_then(Loadable::data)
            .and_then(|tables| tables.iter().find(|table| table.name == key.name))
            .cloned()
            .unwrap_or_else(|| TableRef {
                schema: key.schema.clone(),
                name: key.name.clone(),
                kind: "table".to_string(),
                row_estimate: None,
            })
    }

    /// Closes the connection of `id`, every secondary database session, and resets the catalog.
    pub fn disconnect(&mut self, id: Uuid, cx: &mut Context<Self>) {
        for task in self.disconnect_tasks(id, cx) {
            task.detach();
        }
    }

    /// Reacts to a profile edit.
    ///
    /// Every non-idle session is closed, including secondary database sessions opened while the
    /// primary session stayed idle. When `reconnect_if_active` is set, the primary session is
    /// reopened only if it was active before the edit; a secondary-only session is closed and the
    /// next use opens it with the updated profile. A failed primary session counts as active:
    /// editing its endpoint is the natural way to retry a connection that could not be opened.
    pub fn invalidate_profile(
        &mut self,
        id: Uuid,
        reconnect_if_active: bool,
        cx: &mut Context<Self>,
    ) {
        let primary_was_active = !matches!(self.status(id), ConnectionStatus::Idle);
        if !self.has_live_session(id) {
            return;
        }
        self.disconnect(id, cx);
        if reconnect_if_active && primary_was_active {
            self.ensure_connected(id, cx);
        }
    }

    /// Drops the session of a deleted profile.
    pub fn remove_profile(&mut self, id: Uuid, cx: &mut Context<Self>) {
        self.disconnect(id, cx);
        if self.sessions.remove(&id).is_some() {
            cx.emit(ConnectionEvent::StateChanged(id));
            cx.notify();
        }
    }

    /// Closes every session that is not already idle.
    ///
    /// The returned tasks finish the provider disconnects, so a caller that is shutting the
    /// application down can await them before the I/O runtime goes away. Secondary database
    /// sessions are closed as well and contribute their own tasks.
    pub fn disconnect_all(&mut self, cx: &mut Context<Self>) -> Vec<Task<CoreResult<()>>> {
        let active: Vec<Uuid> = self
            .sessions
            .iter()
            .filter(|(_, session)| !session.is_idle())
            .map(|(id, _)| *id)
            .collect();
        active
            .into_iter()
            .flat_map(|id| self.disconnect_tasks(id, cx))
            .collect()
    }

    /// Closes every session of `id` and returns the tasks that disconnect their providers.
    fn disconnect_tasks(&mut self, id: Uuid, cx: &mut Context<Self>) -> Vec<Task<CoreResult<()>>> {
        let Some(session) = self.sessions.get_mut(&id) else {
            return Vec::new();
        };
        session.generation = session.generation.wrapping_add(1);
        session.catalog.clear();
        session.catalog.supports_resources = false;
        session.catalog.supports_documents = false;
        session.catalog.admin_kinds = &[];
        let mut tasks = Vec::new();
        let state = std::mem::replace(&mut session.state, SessionState::Idle);
        if let SessionState::Ready { connection, .. } = state {
            tasks.push(Self::release_connection(connection, cx));
        }
        // Dropping the secondary sessions makes every in-flight `finish_database_connect` stale,
        // so a late connection is released instead of being installed.
        for db_session in session
            .db_sessions
            .drain()
            .map(|(_, db_session)| db_session)
        {
            if let SessionState::Ready { connection, .. } = db_session.state {
                tasks.push(Self::release_connection(connection, cx));
            }
        }
        cx.emit(ConnectionEvent::StateChanged(id));
        cx.emit(ConnectionEvent::CatalogChanged(id, CatalogScope::All));
        cx.notify();
        tasks
    }

    /// The administration capability and generation of the session that serves `database`.
    fn admin_slot(
        &self,
        id: Uuid,
        database: Option<&str>,
    ) -> Option<(Arc<dyn SqlAdminProvider>, u64)> {
        let session = self.sessions.get(&id)?;
        let slot = slot_for_database(session, database);
        let admin = admin_of(slot.state(session)?)?;
        Some((admin, slot.generation(session)?))
    }

    /// The SQL capability and generation of a ready session.
    fn sql_handle(&self, id: Uuid) -> Option<(Arc<dyn SqlProvider>, u64)> {
        let session = self.sessions.get(&id)?;
        match &session.state {
            SessionState::Ready { sql: Some(sql), .. } => Some((sql.clone(), session.generation)),
            SessionState::Idle
            | SessionState::Connecting { .. }
            | SessionState::Ready { sql: None, .. }
            | SessionState::Failed(_) => None,
        }
    }

    /// The SQL capability and generation of either the primary session or any ready secondary
    /// database session. Used for server-wide metadata (`list_databases`) when a restored console
    /// only opened a secondary database and left the primary session idle.
    fn any_sql_handle(&self, id: Uuid) -> Option<(Arc<dyn SqlProvider>, u64)> {
        if let Some(primary) = self.sql_handle(id) {
            return Some(primary);
        }
        let session = self.sessions.get(&id)?;
        session.db_sessions.values().find_map(|db_session| {
            if let SessionState::Ready { sql: Some(sql), .. } = &db_session.state {
                Some((sql.clone(), session.generation))
            } else {
                None
            }
        })
    }

    /// The resource browsing capability and generation of a ready session.
    fn resource_handle(&self, id: Uuid) -> Option<(Arc<dyn ResourceProvider>, u64)> {
        let session = self.sessions.get(&id)?;
        let SessionState::Ready { connection, .. } = &session.state else {
            return None;
        };
        Some((connection.clone().as_resources()?, session.generation))
    }

    /// The slot, SQL capability and generation that serve `database` right now.
    ///
    /// Returns `None` while the session of `database` is idle, connecting or failed.
    fn sql_slot(
        &self,
        id: Uuid,
        database: Option<&str>,
    ) -> Option<(SessionSlot, Arc<dyn SqlProvider>, u64)> {
        let session = self.sessions.get(&id)?;
        let slot = match database {
            None => SessionSlot::Primary,
            Some(database) if session.primary_database.as_deref() == Some(database) => {
                SessionSlot::Primary
            }
            Some(database) => SessionSlot::Database(database.to_string()),
        };
        let SessionState::Ready { sql: Some(sql), .. } = slot.state(session)? else {
            return None;
        };
        Some((slot.clone(), sql.clone(), slot.generation(session)?))
    }

    /// Applies the result of a connect attempt.
    fn finish_connect(
        &mut self,
        id: Uuid,
        generation: u64,
        result: CoreResult<Arc<dyn ConnectionProvider>>,
        cx: &mut Context<Self>,
    ) {
        // The attempt is only current while the session is still connecting for exactly the same
        // generation. Anything else means a disconnect, a reconnect or a profile removal happened
        // in the meantime, so a late connection must be released instead of being installed.
        let is_current = self.sessions.get(&id).is_some_and(|session| {
            let SessionState::Connecting { generation: active } = &session.state else {
                return false;
            };
            session.generation == generation && *active == generation
        });

        match result {
            Ok(connection) => {
                if !is_current {
                    Self::release_connection(connection, cx).detach();
                    return;
                }
                let sql = connection.clone().as_sql();
                let supports_resources = connection.clone().as_resources().is_some();
                let supports_documents = connection.clone().as_document().is_some();
                let admin_kinds: &'static [AdminObjectKind] = connection
                    .clone()
                    .as_sql_admin()
                    .map_or(&[], |admin| admin.admin_object_kinds());
                if let Some(session) = self.sessions.get_mut(&id) {
                    session.catalog.supports_resources = supports_resources;
                    session.catalog.supports_documents = supports_documents;
                    session.catalog.admin_kinds = admin_kinds;
                    session.state = SessionState::Ready { connection, sql };
                }
                cx.emit(ConnectionEvent::StateChanged(id));
                cx.notify();
            }
            Err(err) => {
                if !is_current {
                    return;
                }
                let host_key_unknown = match &err {
                    CoreError::SshHostKeyUnknown(host_key) => Some((**host_key).clone()),
                    _ => None,
                };
                if let Some(session) = self.sessions.get_mut(&id) {
                    session.state = SessionState::Failed(err.to_string());
                }
                cx.emit(ConnectionEvent::StateChanged(id));
                if let Some(host_key) = host_key_unknown {
                    cx.emit(ConnectionEvent::HostKeyUnknown {
                        profile_id: id,
                        database: None,
                        host_key,
                    });
                }
                cx.notify();
            }
        }
    }

    /// Starts disconnecting a provider that will not be used.
    fn release_connection(
        connection: Arc<dyn ConnectionProvider>,
        cx: &App,
    ) -> Task<CoreResult<()>> {
        runtime::spawn_io(cx, async move { connection.disconnect().await })
    }
}

/// Whether a catalog entry still has to be fetched.
///
/// Only entries that were never requested are loaded automatically. A failed entry keeps its
/// inline error until the user explicitly retries it through [`ConnectionManager::refresh`],
/// which clears the entry back to [`Loadable::NotLoaded`] first; this is what keeps an
/// event-driven reload from looping on a persistent failure.
fn needs_load<T>(entry: &Loadable<T>) -> bool {
    matches!(entry, Loadable::NotLoaded)
}

/// Whether `database` is served by the primary session of `profile`.
///
/// The configured database always is. Without one the provider falls back to its own default
/// (for example `postgres`), which is what the user gets when the profile leaves the field empty.
fn is_primary_database(
    profile: &ConnectionProfile,
    catalog: Option<&Catalog>,
    database: &str,
) -> bool {
    let databases = catalog
        .and_then(|catalog| catalog.databases().data())
        .map(Vec::as_slice);
    resolved_primary_database(profile, databases).as_deref() == Some(database)
}

/// The database the primary session of `profile` connects to.
///
/// The configured database wins; without one the provider's own default is used (`postgres` for
/// PostgreSQL, `master` for SQL Server), and only a provider without a default falls back to the
/// first database the server lists.
pub fn resolved_primary_database(
    profile: &ConnectionProfile,
    databases: Option<&[String]>,
) -> Option<String> {
    if let Some(database) = profile
        .database
        .as_deref()
        .filter(|database| !database.is_empty())
    {
        return Some(database.to_string());
    }
    if let Some(database) = implicit_default_database(profile.kind) {
        return Some(database.to_string());
    }
    databases.and_then(|databases| databases.first()).cloned()
}

/// The database a provider opens when the profile does not name one.
fn implicit_default_database(kind: ServiceKind) -> Option<&'static str> {
    match kind {
        ServiceKind::Postgres => Some("postgres"),
        ServiceKind::Mssql => Some("master"),
        ServiceKind::MySql
        | ServiceKind::Kubernetes
        | ServiceKind::Redis
        | ServiceKind::Kafka
        | ServiceKind::RabbitMq
        | ServiceKind::Minio
        | ServiceKind::Jenkins
        | ServiceKind::MongoDb
        | ServiceKind::Elasticsearch => None,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use gpui_kit::AppContext as _;
    use gpui_kit::TestAppContext;
    use kestrel_core::{
        AdminObject, AdminObjectKind, AdminObjectList, AuthMethod, CollectionIndexInfo,
        CollectionRef, CollectionType, CoreError, CoreResult, DocumentAggregateRequest,
        DocumentFindRequest, DocumentPage, DocumentProvider, Environment, InMemoryProfileStore,
        InMemorySecretStore, PrincipalInfo, ProfileService, ProviderFactory, ProviderRegistry,
        QueryRequest, ResourceDetail, ResourceKind, ResourceRef, ResourceSummary, RoleAttributes,
        RoleInfo, RoutineRef, SecretKey, SecretStore, SequenceRef, ServiceKind, SqlAdminProvider,
        SshHostKey, StatusLevel, TablespaceInfo, TabularResult,
    };
    use tokio::sync::Semaphore;
    use tokio::sync::mpsc;

    use super::{
        Catalog, CatalogScope, ConnectionEvent, ConnectionManager, ConnectionStatus, Loadable,
        TableKey, TableRef, is_primary_database,
    };
    use crate::runtime::TokioRuntime;
    use crate::state::{AppServices, ProfilesModel};

    #[derive(Default)]
    struct Counters {
        connects: AtomicUsize,
        disconnects: AtomicUsize,
        list_databases: AtomicUsize,
        list_tables: AtomicUsize,
        describe_table: AtomicUsize,
        /// Database every opened connection asked for, in connect order.
        databases: std::sync::Mutex<Vec<Option<String>>>,
    }

    impl Counters {
        fn connects(&self) -> usize {
            self.connects.load(Ordering::SeqCst)
        }

        fn disconnects(&self) -> usize {
            self.disconnects.load(Ordering::SeqCst)
        }

        fn list_databases(&self) -> usize {
            self.list_databases.load(Ordering::SeqCst)
        }

        fn list_tables(&self) -> usize {
            self.list_tables.load(Ordering::SeqCst)
        }

        fn describe_table(&self) -> usize {
            self.describe_table.load(Ordering::SeqCst)
        }

        fn opened_databases(&self) -> Vec<Option<String>> {
            self.databases.lock().expect("counters lock").clone()
        }

        fn record_connect(&self, profile: &kestrel_core::ConnectionProfile) {
            self.connects.fetch_add(1, Ordering::SeqCst);
            self.databases
                .lock()
                .expect("counters lock")
                .push(profile.database.clone());
        }
    }

    struct MockConnection {
        profile_id: uuid::Uuid,
        kind: ServiceKind,
        read_only: bool,
        counters: Arc<Counters>,
    }

    #[async_trait]
    impl kestrel_core::ConnectionProvider for MockConnection {
        fn id(&self) -> uuid::Uuid {
            self.profile_id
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
            self.counters.disconnects.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn as_sql(self: Arc<Self>) -> Option<Arc<dyn kestrel_core::SqlProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl kestrel_core::SqlProvider for MockConnection {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            self.counters.list_databases.fetch_add(1, Ordering::SeqCst);
            Ok(vec!["app".to_string()])
        }

        async fn list_tables(&self, schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            self.counters.list_tables.fetch_add(1, Ordering::SeqCst);
            Ok(vec![TableRef {
                schema: schema.map(str::to_string),
                name: "users".to_string(),
                kind: "table".to_string(),

                row_estimate: None,
            }])
        }

        async fn describe_table(
            &self,
            table: &TableRef,
        ) -> CoreResult<Vec<kestrel_core::ColumnMeta>> {
            self.counters.describe_table.fetch_add(1, Ordering::SeqCst);
            Ok(vec![
                kestrel_core::ColumnMeta::new("id"),
                kestrel_core::ColumnMeta::new(format!("{}_name", table.name)),
            ])
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }
    }

    struct MockFactory {
        counters: Arc<Counters>,
        gate: Option<Arc<Semaphore>>,
    }

    #[async_trait]
    impl ProviderFactory for MockFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &kestrel_core::ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn kestrel_core::ConnectionProvider>> {
            self.counters.record_connect(profile);
            if let Some(gate) = self.gate.clone() {
                let permit = gate
                    .acquire()
                    .await
                    .map_err(|err| CoreError::Internal(err.to_string()))?;
                permit.forget();
            }
            Ok(Arc::new(MockConnection {
                profile_id: profile.id,
                kind: profile.kind,
                read_only: profile.read_only,
                counters: self.counters.clone(),
            }))
        }
    }

    /// Factory whose first connection attempt fails and whose later attempts succeed.
    struct RetryFactory {
        counters: Arc<Counters>,
        attempts: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ProviderFactory for RetryFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &kestrel_core::ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn kestrel_core::ConnectionProvider>> {
            self.counters.record_connect(profile);
            if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(CoreError::Internal("connection refused".to_string()));
            }
            Ok(Arc::new(MockConnection {
                profile_id: profile.id,
                kind: profile.kind,
                read_only: profile.read_only,
                counters: self.counters.clone(),
            }))
        }
    }

    /// Factory whose first connection attempt reports an unknown SSH host key, then succeeds.
    struct HostKeyFactory {
        counters: Arc<Counters>,
        attempts: Arc<AtomicUsize>,
        host_key: SshHostKey,
    }

    #[async_trait]
    impl ProviderFactory for HostKeyFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &kestrel_core::ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn kestrel_core::ConnectionProvider>> {
            self.counters.record_connect(profile);
            if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(CoreError::SshHostKeyUnknown(Box::new(
                    self.host_key.clone(),
                )));
            }
            Ok(Arc::new(MockConnection {
                profile_id: profile.id,
                kind: profile.kind,
                read_only: profile.read_only,
                counters: self.counters.clone(),
            }))
        }
    }

    #[derive(Default)]
    struct DocumentCounters {
        connects: AtomicUsize,
        disconnects: AtomicUsize,
        doc_list_databases: AtomicUsize,
        doc_list_collections: AtomicUsize,
        doc_list_indexes: AtomicUsize,
        doc_list_collections_dbs: std::sync::Mutex<Vec<String>>,
        sql_list_databases: AtomicUsize,
        sql_list_tables: AtomicUsize,
        sql_list_routines: AtomicUsize,
        sql_list_sequences: AtomicUsize,
        sql_describe_table: AtomicUsize,
        sql_describe_object: AtomicUsize,
        connected_read_only: std::sync::Mutex<Vec<bool>>,
    }

    struct MockDocumentConnection {
        profile_id: uuid::Uuid,
        read_only: bool,
        counters: Arc<DocumentCounters>,
    }

    #[async_trait]
    impl kestrel_core::ConnectionProvider for MockDocumentConnection {
        fn id(&self) -> uuid::Uuid {
            self.profile_id
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::MongoDb
        }

        fn read_only(&self) -> bool {
            self.read_only
        }

        async fn test_connection(&self) -> CoreResult<()> {
            Ok(())
        }

        async fn disconnect(&self) -> CoreResult<()> {
            self.counters.disconnects.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn as_sql(self: Arc<Self>) -> Option<Arc<dyn kestrel_core::SqlProvider>> {
            Some(self)
        }

        fn as_document(self: Arc<Self>) -> Option<Arc<dyn DocumentProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl DocumentProvider for MockDocumentConnection {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            self.counters
                .doc_list_databases
                .fetch_add(1, Ordering::SeqCst);
            Ok(vec!["app".to_string(), "analytics".to_string()])
        }

        async fn list_collections(&self, database: &str) -> CoreResult<Vec<CollectionRef>> {
            self.counters
                .doc_list_collections
                .fetch_add(1, Ordering::SeqCst);
            self.counters
                .doc_list_collections_dbs
                .lock()
                .expect("counters lock")
                .push(database.to_string());
            match database {
                "app" => Ok(vec![
                    CollectionRef {
                        name: "users".to_string(),
                        collection_type: CollectionType::Collection,
                        doc_count_estimate: Some(12_430),
                    },
                    CollectionRef {
                        name: "events".to_string(),
                        collection_type: CollectionType::TimeSeries,
                        doc_count_estimate: None,
                    },
                    CollectionRef {
                        name: "active_users".to_string(),
                        collection_type: CollectionType::View,
                        doc_count_estimate: None,
                    },
                    CollectionRef {
                        name: "archive".to_string(),
                        collection_type: CollectionType::Other("custom".to_string()),
                        doc_count_estimate: Some(7),
                    },
                ]),
                "analytics" => Ok(vec![CollectionRef {
                    name: "reports".to_string(),
                    collection_type: CollectionType::Collection,
                    doc_count_estimate: Some(42),
                }]),
                _ => Ok(Vec::new()),
            }
        }

        async fn list_indexes(
            &self,
            database: &str,
            collection: &str,
        ) -> CoreResult<Vec<CollectionIndexInfo>> {
            self.counters
                .doc_list_indexes
                .fetch_add(1, Ordering::SeqCst);
            if database == "app" && collection == "users" {
                Ok(vec![
                    CollectionIndexInfo {
                        name: "_id_".to_string(),
                        keys: vec![("_id".to_string(), "1".to_string())],
                        unique: true,
                        sparse: false,
                        ttl_seconds: None,
                        partial_filter_ejson: None,
                    },
                    CollectionIndexInfo {
                        name: "email_1".to_string(),
                        keys: vec![
                            ("email".to_string(), "1".to_string()),
                            ("tier".to_string(), "-1".to_string()),
                        ],
                        unique: true,
                        sparse: true,
                        ttl_seconds: Some(3600),
                        partial_filter_ejson: Some(r#"{"active":true}"#.to_string()),
                    },
                ])
            } else {
                Ok(Vec::new())
            }
        }

        async fn find_documents(&self, _request: DocumentFindRequest) -> CoreResult<DocumentPage> {
            Ok(DocumentPage {
                documents: Vec::new(),
                has_more: false,
                total: None,
                total_is_estimate: false,
                elapsed_ms: 0,
            })
        }

        async fn aggregate(&self, _request: DocumentAggregateRequest) -> CoreResult<DocumentPage> {
            Err(CoreError::Unsupported(
                "document aggregation is not used in this test",
            ))
        }

        async fn insert_document(
            &self,
            _database: &str,
            _collection: &str,
            _doc_json: &str,
        ) -> CoreResult<String> {
            Err(CoreError::Unsupported("read-only test provider"))
        }

        async fn replace_document(
            &self,
            _database: &str,
            _collection: &str,
            _id_ejson: &str,
            _doc_json: &str,
        ) -> CoreResult<()> {
            Err(CoreError::Unsupported("read-only test provider"))
        }

        async fn delete_document(
            &self,
            _database: &str,
            _collection: &str,
            _id_ejson: &str,
        ) -> CoreResult<bool> {
            Err(CoreError::Unsupported("read-only test provider"))
        }
    }

    #[async_trait]
    impl kestrel_core::SqlProvider for MockDocumentConnection {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            self.counters
                .sql_list_databases
                .fetch_add(1, Ordering::SeqCst);
            Ok(vec!["sql_db".to_string()])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            self.counters.sql_list_tables.fetch_add(1, Ordering::SeqCst);
            Ok(vec![TableRef {
                schema: None,
                name: "sql_table".to_string(),
                kind: "table".to_string(),
                row_estimate: None,
            }])
        }

        async fn describe_table(
            &self,
            _table: &TableRef,
        ) -> CoreResult<Vec<kestrel_core::ColumnMeta>> {
            self.counters
                .sql_describe_table
                .fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }

        async fn describe_object(&self, _name: &str) -> CoreResult<kestrel_core::ObjectDetails> {
            self.counters
                .sql_describe_object
                .fetch_add(1, Ordering::SeqCst);
            Err(CoreError::Unsupported("not used"))
        }

        async fn list_routines(&self, _schema: Option<&str>) -> CoreResult<Vec<RoutineRef>> {
            self.counters
                .sql_list_routines
                .fetch_add(1, Ordering::SeqCst);
            Ok(vec![RoutineRef {
                schema: None,
                name: "sql_routine".to_string(),
                kind: kestrel_core::RoutineKind::Function,
                arguments: None,
                return_type: None,
            }])
        }

        async fn list_sequences(&self, _schema: Option<&str>) -> CoreResult<Vec<SequenceRef>> {
            self.counters
                .sql_list_sequences
                .fetch_add(1, Ordering::SeqCst);
            Ok(vec![SequenceRef {
                schema: None,
                name: "sql_sequence".to_string(),
                data_type: "bigint".to_string(),
                start_value: None,
                increment: None,
                current_value: None,
            }])
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }
    }

    struct MockDocumentFactory {
        counters: Arc<DocumentCounters>,
    }

    #[async_trait]
    impl ProviderFactory for MockDocumentFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::MongoDb
        }

        async fn connect(
            &self,
            profile: &kestrel_core::ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn kestrel_core::ConnectionProvider>> {
            self.counters.connects.fetch_add(1, Ordering::SeqCst);
            self.counters
                .connected_read_only
                .lock()
                .expect("counters lock")
                .push(profile.read_only);
            Ok(Arc::new(MockDocumentConnection {
                profile_id: profile.id,
                read_only: profile.read_only,
                counters: self.counters.clone(),
            }))
        }
    }

    #[derive(Default)]
    struct ResourceCounters {
        roots: AtomicUsize,
        lists: AtomicUsize,
    }

    /// Cluster provider that serves one namespace with one pod.
    struct MockResourceConnection {
        profile_id: uuid::Uuid,
        counters: Arc<ResourceCounters>,
        fail: bool,
    }

    #[async_trait]
    impl kestrel_core::ConnectionProvider for MockResourceConnection {
        fn id(&self) -> uuid::Uuid {
            self.profile_id
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::Kubernetes
        }

        fn read_only(&self) -> bool {
            true
        }

        async fn test_connection(&self) -> CoreResult<()> {
            Ok(())
        }

        async fn disconnect(&self) -> CoreResult<()> {
            Ok(())
        }

        fn as_resources(self: Arc<Self>) -> Option<Arc<dyn kestrel_core::ResourceProvider>> {
            Some(self)
        }

        fn as_logs(self: Arc<Self>) -> Option<Arc<dyn kestrel_core::LogStreamProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl kestrel_core::ResourceProvider for MockResourceConnection {
        fn root_kinds(&self) -> &[ResourceKind] {
            &[ResourceKind::Namespace]
        }

        fn child_kinds(&self, parent: &ResourceKind) -> &[ResourceKind] {
            match parent {
                ResourceKind::Namespace => &[ResourceKind::Pod],
                _ => &[],
            }
        }

        async fn list(
            &self,
            kind: &ResourceKind,
            namespace: Option<&str>,
        ) -> CoreResult<Vec<ResourceSummary>> {
            match kind {
                ResourceKind::Namespace => {
                    self.counters.roots.fetch_add(1, Ordering::SeqCst);
                    if self.fail {
                        return Err(CoreError::Connection(
                            "the API server is unavailable".to_string(),
                        ));
                    }
                    Ok(vec![
                        namespace_summary("payments"),
                        namespace_summary("default"),
                    ])
                }
                ResourceKind::Pod if namespace == Some("payments") => {
                    self.counters.lists.fetch_add(1, Ordering::SeqCst);
                    if self.fail {
                        return Err(CoreError::Connection(
                            "the API server is unavailable".to_string(),
                        ));
                    }
                    Ok(vec![ResourceSummary {
                        reference: ResourceRef {
                            kind: ResourceKind::Pod,
                            namespace: Some("payments".to_string()),
                            name: "api-0".to_string(),
                        },
                        status: Some("Running".to_string()),
                        level: StatusLevel::Ok,
                        detail: Some("1/1".to_string()),
                        age: Some("2d".to_string()),
                        containers: vec!["api".to_string()],
                    }])
                }
                _ => Ok(Vec::new()),
            }
        }

        async fn inspect(&self, _reference: &ResourceRef) -> CoreResult<ResourceDetail> {
            Ok(ResourceDetail {
                yaml: "kind: Pod".to_string(),
                describe: "Name: api-0".to_string(),
            })
        }
    }

    #[async_trait]
    impl kestrel_core::LogStreamProvider for MockResourceConnection {
        async fn stream_logs(
            &self,
            _request: kestrel_core::LogRequest,
        ) -> CoreResult<mpsc::Receiver<CoreResult<kestrel_core::LogLine>>> {
            Err(CoreError::Unsupported("logs are not used in this test"))
        }
    }

    struct ResourceFactory {
        counters: Arc<ResourceCounters>,
        fail: bool,
    }

    #[async_trait]
    impl ProviderFactory for ResourceFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Kubernetes
        }

        async fn connect(
            &self,
            profile: &kestrel_core::ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn kestrel_core::ConnectionProvider>> {
            Ok(Arc::new(MockResourceConnection {
                profile_id: profile.id,
                counters: self.counters.clone(),
                fail: self.fail,
            }))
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

    fn sample_profile(name: &str) -> kestrel_core::ConnectionProfile {
        let mut profile = kestrel_core::ConnectionProfile::new(
            name,
            ServiceKind::Postgres,
            Environment::Dev,
            "localhost",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(uuid::Uuid::nil()),
            },
        );
        profile.database = Some("app".to_string());
        profile.auth = AuthMethod::Credentials {
            username: "kestrel".to_string(),
            secret_key: SecretKey::for_profile(profile.id),
        };
        profile
    }

    fn cluster_profile(name: &str) -> kestrel_core::ConnectionProfile {
        let mut profile = kestrel_core::ConnectionProfile::new(
            name,
            ServiceKind::Kubernetes,
            Environment::Dev,
            "",
            AuthMethod::Kubeconfig {
                path: None,
                context: "kind".to_string(),
            },
        );
        profile.database = Some("payments".to_string());
        profile
    }

    fn install_services(cx: &mut gpui_kit::App, factory: Arc<dyn ProviderFactory>) {
        let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        let profiles = Arc::new(ProfileService::new(
            Arc::new(InMemoryProfileStore::new()),
            secrets.clone(),
        ));
        let providers = ProviderRegistry::new();
        providers.register(factory);

        cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
        cx.set_global(AppServices {
            profiles,
            secrets,
            providers: Arc::new(providers),
            ai: Arc::new(crate::test_support::TestAiAssistant::new()),
            startup_warning: None,
            ssh_host_keys: AppServices::noop_ssh_host_keys(),
        });
    }

    fn build(
        cx: &mut TestAppContext,
        profiles: Vec<kestrel_core::ConnectionProfile>,
        factory: Arc<dyn ProviderFactory>,
    ) -> (
        gpui_kit::Entity<ProfilesModel>,
        gpui_kit::Entity<ConnectionManager>,
    ) {
        cx.update(|cx| install_services(cx, factory));
        // Connection results cross a real Tokio worker, so the test scheduler must not treat the
        // wakeups from those threads as non-determinism.
        cx.executor().allow_parking();

        let profiles = cx.new(|_| ProfilesModel::new(profiles, None));
        let manager = cx.new(|_| ConnectionManager::new(profiles.clone()));
        (profiles, manager)
    }

    /// Drives the test scheduler until `ready` holds, letting real I/O threads report back.
    fn settle(cx: &mut TestAppContext, mut ready: impl FnMut(&mut TestAppContext) -> bool) {
        for _ in 0..600 {
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cx.run_until_parked();
    }

    fn loaded_databases(
        manager: &gpui_kit::Entity<ConnectionManager>,
        cx: &mut TestAppContext,
        id: uuid::Uuid,
    ) -> Option<Vec<String>> {
        manager.read_with(cx, |manager, _| {
            manager
                .catalog(id)
                .and_then(|catalog| catalog.databases().data().cloned())
        })
    }

    fn loaded_tables(
        manager: &gpui_kit::Entity<ConnectionManager>,
        cx: &mut TestAppContext,
        id: uuid::Uuid,
        database: Option<&str>,
        schema: Option<&str>,
    ) -> Option<Vec<TableRef>> {
        manager.read_with(cx, |manager, _| {
            manager
                .catalog(id)
                .and_then(|catalog| catalog.tables(database, schema))
                .and_then(|entry| entry.data().cloned())
        })
    }

    fn loaded_columns(
        manager: &gpui_kit::Entity<ConnectionManager>,
        cx: &mut TestAppContext,
        id: uuid::Uuid,
        key: &TableKey,
    ) -> Option<Vec<kestrel_core::ColumnMeta>> {
        manager.read_with(cx, |manager, _| {
            manager
                .catalog(id)
                .and_then(|catalog| catalog.columns(key))
                .and_then(|entry| entry.data().cloned())
        })
    }

    #[test]
    fn loadable_helpers_and_catalog_defaults() {
        let mut loadable: Loadable<Vec<String>> = Loadable::default();
        assert!(!loadable.is_loading());
        assert!(!loadable.is_loaded());
        assert!(loadable.data().is_none());
        assert!(loadable.error().is_none());

        loadable = Loadable::Loading;
        assert!(loadable.is_loading());

        loadable = Loadable::Failed("boom".to_string());
        assert_eq!(loadable.error(), Some("boom"));

        loadable = Loadable::Loaded(vec!["app".to_string()], std::time::Instant::now());
        assert!(loadable.is_loaded());
        assert_eq!(loadable.data().map(Vec::len), Some(1));

        let mut catalog = Catalog::default();
        assert!(catalog.databases().data().is_none());
        assert!(catalog.tables(Some("app"), None).is_none());
        catalog.databases = Loadable::Loading;
        catalog.clear_scope(&CatalogScope::All);
        assert!(catalog.databases().data().is_none());
        assert!(!catalog.databases().is_loading());

        catalog.resources.roots = Loadable::Loading;
        catalog.resources.children.insert(
            ("payments".to_string(), ResourceKind::Pod),
            Loadable::Loading,
        );
        catalog.clear_scope(&CatalogScope::ResourceKind {
            namespace: "payments".to_string(),
            kind: ResourceKind::Pod,
        });
        assert!(
            catalog
                .resource_children("payments", &ResourceKind::Pod)
                .is_none(),
            "refreshing one kind drops only its entry"
        );
        catalog.clear_scope(&CatalogScope::ResourceRoots);
        assert!(
            !catalog.resource_roots().is_loading(),
            "refreshing the roots drops every resource entry"
        );
    }

    #[gpui_kit::test]
    fn concurrent_ensure_connected_connects_once(cx: &mut TestAppContext) {
        let counters = Arc::new(Counters::default());
        let gate = Arc::new(Semaphore::new(0));
        let factory = Arc::new(MockFactory {
            counters: counters.clone(),
            gate: Some(gate.clone()),
        });
        let profile = sample_profile("concurrent");
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| {
            manager.ensure_connected(id, cx);
            manager.ensure_connected(id, cx);
        });
        assert!(
            manager.read_with(cx, |manager, _| manager.is_connecting(id)),
            "the first attempt is still in flight"
        );

        gate.add_permits(1);
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });

        assert_eq!(
            counters.connects(),
            1,
            "a second ensure_connected while connecting must not open another connection"
        );
        assert!(
            manager.read_with(cx, |manager, _| manager.sql(id).is_some()),
            "the session must expose the SQL capability of the provider"
        );
    }

    #[gpui_kit::test]
    fn stale_generation_connection_is_disconnected(cx: &mut TestAppContext) {
        let counters = Arc::new(Counters::default());
        let gate = Arc::new(Semaphore::new(0));
        let factory = Arc::new(MockFactory {
            counters: counters.clone(),
            gate: Some(gate.clone()),
        });
        let profile = sample_profile("stale");
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        assert!(manager.read_with(cx, |manager, _| manager.is_connecting(id)));

        // Disconnect while the connection attempt is still blocked inside the factory.
        manager.update(cx, |manager, cx| manager.disconnect(id, cx));
        assert_eq!(
            manager.read_with(cx, |manager, _| manager.status(id)),
            ConnectionStatus::Idle
        );

        gate.add_permits(1);
        settle(cx, |_| counters.disconnects() == 1);

        assert_eq!(counters.connects(), 1);
        assert_eq!(
            counters.disconnects(),
            1,
            "the late connection must be released instead of leaked"
        );
        assert_eq!(
            manager.read_with(cx, |manager, _| manager.status(id)),
            ConnectionStatus::Idle
        );
        assert!(manager.read_with(cx, |manager, _| manager.connection(id).is_none()));
    }

    #[gpui_kit::test]
    fn catalog_loads_deduplicate_and_refresh_clears_subtree(cx: &mut TestAppContext) {
        let counters = Arc::new(Counters::default());
        let factory = Arc::new(MockFactory {
            counters: counters.clone(),
            gate: None,
        });
        let profile = sample_profile("catalog");
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });

        // The database list is fetched once and reused while it stays loaded.
        manager.update(cx, |manager, cx| manager.load_databases(id, cx));
        settle(cx, |cx| loaded_databases(&manager, cx, id).is_some());
        assert_eq!(
            loaded_databases(&manager, cx, id),
            Some(vec!["app".to_string()])
        );

        manager.update(cx, |manager, cx| manager.load_databases(id, cx));
        assert_eq!(
            counters.list_databases(),
            1,
            "a loaded list is not fetched again"
        );
        assert!(
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .is_some_and(|catalog| catalog.databases().is_loaded())
            }),
            "a duplicate load request leaves the loaded list in place"
        );

        // Tables are keyed by database/schema and deduplicated the same way.
        manager.update(cx, |manager, cx| {
            manager.load_tables(id, Some("app".to_string()), None, cx);
        });
        settle(cx, |cx| {
            loaded_tables(&manager, cx, id, Some("app"), None).is_some()
        });
        let tables = loaded_tables(&manager, cx, id, Some("app"), None).expect("tables loaded");
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].name, "users");
        assert_eq!(
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .map(|catalog| catalog.tables_in_database("app").len())
            }),
            Some(1)
        );

        manager.update(cx, |manager, cx| {
            manager.load_tables(id, Some("app".to_string()), None, cx);
        });
        assert_eq!(
            counters.list_tables(),
            1,
            "a loaded table list is not fetched again"
        );

        // Columns are keyed by (database, schema, name).
        let table = TableRef {
            schema: None,
            name: "users".to_string(),
            kind: "table".to_string(),

            row_estimate: None,
        };
        let key = TableKey::from_ref(Some("app".to_string()), &table);
        manager.update(cx, |manager, cx| {
            manager.load_columns(id, Some("app".to_string()), table.clone(), cx);
        });
        settle(cx, |cx| loaded_columns(&manager, cx, id, &key).is_some());
        assert_eq!(
            loaded_columns(&manager, cx, id, &key).map(|columns| columns.len()),
            Some(2)
        );
        manager.update(cx, |manager, cx| {
            manager.load_columns(id, Some("app".to_string()), table.clone(), cx);
        });
        assert_eq!(
            counters.describe_table(),
            1,
            "loaded columns are not described again"
        );

        // Refreshing one relation keeps the rest of the catalog and reloads only its columns.
        manager.update(cx, |manager, cx| {
            manager.refresh(id, CatalogScope::Columns(key.clone()), cx);
        });
        assert_eq!(
            loaded_databases(&manager, cx, id),
            Some(vec!["app".to_string()]),
            "refreshing columns keeps the database list"
        );
        assert_eq!(
            loaded_tables(&manager, cx, id, Some("app"), None),
            Some(tables.clone()),
            "refreshing columns keeps the table list"
        );
        settle(cx, |cx| loaded_columns(&manager, cx, id, &key).is_some());
        assert_eq!(
            counters.describe_table(),
            2,
            "refreshing one relation re-describes exactly that relation"
        );

        // Refreshing the table list drops the columns stored below it.
        manager.update(cx, |manager, cx| {
            manager.refresh(
                id,
                CatalogScope::Tables {
                    database: Some("app".to_string()),
                    schema: None,
                },
                cx,
            );
        });
        assert!(
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.columns(&key))
                    .is_none()
            }),
            "refreshing a table list clears the columns below it"
        );
        settle(cx, |cx| {
            loaded_tables(&manager, cx, id, Some("app"), None).is_some()
        });
        assert_eq!(counters.list_tables(), 2);
        assert_eq!(
            counters.describe_table(),
            2,
            "refreshing a table list does not describe columns"
        );

        // Refreshing everything clears the catalog and reloads the visible roots.
        manager.update(cx, |manager, cx| manager.refresh(id, CatalogScope::All, cx));
        settle(cx, |cx| {
            loaded_databases(&manager, cx, id).is_some()
                && loaded_tables(&manager, cx, id, Some("app"), None).is_some()
        });
        assert_eq!(counters.list_databases(), 2);
        assert_eq!(counters.list_tables(), 3);
        assert!(
            manager.read_with(cx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog.databases().is_loaded() && catalog.columns.is_empty()
                })
            }),
            "a full refresh drops the column cache"
        );
        assert!(matches!(
            manager.read_with(cx, |manager, _| manager
                .catalog(id)
                .map(|catalog| { catalog.databases().is_loaded() })),
            Some(true)
        ));

        // Refreshing a schema-less table scope drops schema-qualified entries from the same
        // database, including the detailed metadata and routine/sequence caches.
        let public_table = TableRef {
            schema: Some("public".to_string()),
            name: "users".to_string(),
            kind: "table".to_string(),
            row_estimate: None,
        };
        let public_key = TableKey::from_ref(Some("app".to_string()), &public_table);
        manager.update(cx, |manager, _| {
            let catalog = &mut manager
                .sessions
                .get_mut(&id)
                .expect("session exists")
                .catalog;
            catalog.columns.insert(
                public_key.clone(),
                Loadable::Loaded(Vec::new(), std::time::Instant::now()),
            );
            catalog.details.insert(
                public_key.clone(),
                Loadable::Loaded(
                    Arc::new(kestrel_core::ObjectDetails {
                        schema: "public".to_string(),
                        name: "users".to_string(),
                        kind: "table".to_string(),
                        columns: Vec::new(),
                        indexes: Vec::new(),
                        foreign_keys: Vec::new(),
                        referenced_by: Vec::new(),
                        row_estimate: None,
                        triggers: Vec::new(),
                    }),
                    std::time::Instant::now(),
                ),
            );
            catalog
                .routines
                .insert(Some("app".to_string()), Loadable::Loading);
            catalog
                .sequences
                .insert(Some("app".to_string()), Loadable::Loading);
            catalog.clear_scope(&CatalogScope::Tables {
                database: Some("app".to_string()),
                schema: None,
            });
            assert!(
                !catalog.columns.contains_key(&public_key),
                "schema-less table refresh drops schema-qualified columns"
            );
            assert!(
                !catalog.details.contains_key(&public_key),
                "schema-less table refresh drops schema-qualified details"
            );
            assert!(!catalog.routines.contains_key(&Some("app".to_string())));
            assert!(!catalog.sequences.contains_key(&Some("app".to_string())));
        });
    }

    #[gpui_kit::test]
    fn mongodb_catalog_uses_primary_document_session_without_secondary_connections(
        cx: &mut TestAppContext,
    ) {
        let counters = Arc::new(DocumentCounters::default());
        let factory = Arc::new(MockDocumentFactory {
            counters: counters.clone(),
        });
        let mut profile = sample_profile("mongo");
        profile.kind = ServiceKind::MongoDb;
        profile.database = Some("app".to_string());
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });
        assert!(manager.read_with(cx, |manager, _| manager.documents(id).is_some()));
        assert!(manager.read_with(cx, |manager, _| {
            manager
                .catalog(id)
                .is_some_and(|catalog| catalog.supports_documents && !catalog.supports_resources)
        }));
        assert_eq!(counters.connects.load(Ordering::SeqCst), 1);

        manager.update(cx, |manager, cx| manager.load_databases(id, cx));
        settle(cx, |cx| loaded_databases(&manager, cx, id).is_some());
        assert_eq!(
            loaded_databases(&manager, cx, id),
            Some(vec!["app".to_string(), "analytics".to_string()])
        );
        assert_eq!(counters.doc_list_databases.load(Ordering::SeqCst), 1);
        assert_eq!(counters.sql_list_databases.load(Ordering::SeqCst), 0);

        manager.update(cx, |manager, cx| {
            manager.load_tables(id, Some("app".to_string()), None, cx);
        });
        settle(cx, |cx| {
            loaded_tables(&manager, cx, id, Some("app"), None).is_some()
        });
        let tables = loaded_tables(&manager, cx, id, Some("app"), None).expect("tables loaded");
        let table_named = |name: &str| {
            tables
                .iter()
                .find(|table| table.name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
        };
        let users = table_named("users");
        assert_eq!(users.kind, "collection");
        assert_eq!(users.schema, None);
        assert_eq!(users.row_estimate, Some(12_430));
        assert_eq!(table_named("events").kind, "timeseries");
        assert_eq!(table_named("active_users").kind, "view");
        assert_eq!(table_named("archive").kind, "custom");
        assert_eq!(table_named("archive").row_estimate, Some(7));
        assert_eq!(counters.sql_list_tables.load(Ordering::SeqCst), 0);

        // Expanding a second database reuses the primary document session.
        manager.update(cx, |manager, cx| {
            manager.ensure_database_connected(id, "analytics".to_string(), cx);
            manager.load_tables(id, Some("analytics".to_string()), None, cx);
        });
        settle(cx, |cx| {
            loaded_tables(&manager, cx, id, Some("analytics"), None).is_some()
        });
        assert_eq!(
            loaded_tables(&manager, cx, id, Some("analytics"), None).map(|tables| tables
                .into_iter()
                .map(|table| table.name)
                .collect::<Vec<_>>()),
            Some(vec!["reports".to_string()])
        );
        assert_eq!(counters.connects.load(Ordering::SeqCst), 1);
        assert_eq!(
            manager.read_with(cx, |manager, _| manager.database_status(id, "analytics")),
            ConnectionStatus::Ready
        );
        assert!(manager.read_with(cx, |manager, _| {
            manager.database_status(id, "app") == ConnectionStatus::Ready
                && manager
                    .sessions
                    .get(&id)
                    .is_some_and(|session| session.db_sessions.is_empty())
        }));
        assert_eq!(counters.doc_list_collections.load(Ordering::SeqCst), 2);
        assert_eq!(
            counters
                .doc_list_collections_dbs
                .lock()
                .expect("counters lock")
                .as_slice(),
            ["app".to_string(), "analytics".to_string()]
        );

        let users_ref = TableRef {
            schema: None,
            name: "users".to_string(),
            kind: "collection".to_string(),
            row_estimate: Some(12_430),
        };
        let key = TableKey::from_ref(Some("app".to_string()), &users_ref);
        manager.update(cx, |manager, cx| {
            manager.load_details(id, Some("app".to_string()), users_ref.clone(), cx);
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.details(&key))
                    .is_some_and(Loadable::is_loaded)
            })
        });
        let details = manager
            .read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.details(&key))
                    .and_then(Loadable::data)
                    .cloned()
            })
            .expect("details loaded");
        assert!(details.columns.is_empty());
        assert!(details.foreign_keys.is_empty());
        assert!(details.triggers.is_empty());
        assert_eq!(details.indexes.len(), 2);
        let id_index = details
            .indexes
            .iter()
            .find(|index| index.name == "_id_")
            .expect("_id_ index");
        assert!(id_index.primary);
        assert!(id_index.unique);
        assert_eq!(id_index.columns, vec!["_id (1)".to_string()]);
        let email_index = details
            .indexes
            .iter()
            .find(|index| index.name == "email_1")
            .expect("email index");
        assert!(!email_index.primary);
        assert!(email_index.unique);
        assert_eq!(
            email_index.columns,
            vec!["email (1)".to_string(), "tier (-1)".to_string()]
        );
        assert_eq!(counters.doc_list_indexes.load(Ordering::SeqCst), 1);
        assert_eq!(counters.sql_describe_object.load(Ordering::SeqCst), 0);
        assert_eq!(counters.sql_describe_table.load(Ordering::SeqCst), 0);
        assert_eq!(counters.sql_list_routines.load(Ordering::SeqCst), 0);
        assert_eq!(counters.sql_list_sequences.load(Ordering::SeqCst), 0);

        manager.update(cx, |manager, cx| manager.disconnect(id, cx));
        assert!(manager.read_with(cx, |manager, _| {
            manager.documents(id).is_none()
                && manager
                    .catalog(id)
                    .is_some_and(|catalog| !catalog.supports_documents)
        }));
        settle(cx, |_| counters.disconnects.load(Ordering::SeqCst) == 1);
    }

    #[gpui_kit::test]
    fn remove_profile_and_disconnect_all_release_connections(cx: &mut TestAppContext) {
        let counters = Arc::new(Counters::default());
        let factory = Arc::new(MockFactory {
            counters: counters.clone(),
            gate: None,
        });
        let first = sample_profile("first");
        let second = sample_profile("second");
        let (first_id, second_id) = (first.id, second.id);
        let (_, manager) = build(cx, vec![first, second], factory);

        for id in [first_id, second_id] {
            manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        }
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager.is_connected(first_id) && manager.is_connected(second_id)
            })
        });
        assert_eq!(counters.connects(), 2);

        manager.update(cx, |manager, cx| manager.remove_profile(first_id, cx));
        settle(cx, |_| counters.disconnects() == 1);
        assert_eq!(
            manager.read_with(cx, |manager, _| manager.status(first_id)),
            ConnectionStatus::Idle
        );
        assert!(
            manager.read_with(cx, |manager, _| manager.connection(first_id).is_none()),
            "a removed profile keeps no provider alive"
        );

        let _ = manager.update(cx, |manager, cx| manager.disconnect_all(cx));
        settle(cx, |_| counters.disconnects() == 2);
        assert_eq!(
            manager.read_with(cx, |manager, _| manager.status(second_id)),
            ConnectionStatus::Idle
        );
        assert!(
            manager.read_with(cx, |manager, _| manager.connection(second_id).is_none()),
            "disconnect_all releases every remaining provider"
        );
        assert_eq!(
            counters.disconnects(),
            2,
            "each live provider is disconnected exactly once"
        );
    }

    #[gpui_kit::test]
    fn disconnect_all_returns_tasks_that_finish_the_disconnect(cx: &mut TestAppContext) {
        let counters = Arc::new(Counters::default());
        let factory = Arc::new(MockFactory {
            counters: counters.clone(),
            gate: None,
        });
        let first = sample_profile("first");
        let second = sample_profile("second");
        let (first_id, second_id) = (first.id, second.id);
        let (_, manager) = build(cx, vec![first, second], factory);

        for id in [first_id, second_id] {
            manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        }
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager.is_connected(first_id) && manager.is_connected(second_id)
            })
        });

        let tasks = manager.update(cx, |manager, cx| manager.disconnect_all(cx));
        assert_eq!(
            tasks.len(),
            2,
            "every live session contributes one disconnect task"
        );

        // The quit path awaits these tasks, so they must complete the provider disconnects.
        let finished = Arc::new(AtomicUsize::new(0));
        let finished_by_task = finished.clone();
        cx.spawn(async move |_| {
            for task in tasks {
                task.await.expect("the provider disconnects cleanly");
                finished_by_task.fetch_add(1, Ordering::SeqCst);
            }
        })
        .detach();

        settle(cx, |_| finished.load(Ordering::SeqCst) == 2);
        assert_eq!(finished.load(Ordering::SeqCst), 2);
        assert_eq!(counters.disconnects(), 2);
        assert!(
            !manager.read_with(cx, |manager, _| {
                manager.is_connected(first_id) || manager.is_connected(second_id)
            }),
            "no session is left connected after disconnect_all"
        );
    }

    #[gpui_kit::test]
    fn full_refresh_without_a_configured_database_leaves_tables_to_the_explorer(
        cx: &mut TestAppContext,
    ) {
        let counters = Arc::new(Counters::default());
        let factory = Arc::new(MockFactory {
            counters: counters.clone(),
            gate: None,
        });
        let mut profile = sample_profile("no-database");
        profile.database = None;
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });

        manager.update(cx, |manager, cx| manager.refresh(id, CatalogScope::All, cx));
        settle(cx, |cx| loaded_databases(&manager, cx, id).is_some());

        assert_eq!(counters.list_databases(), 1);
        assert_eq!(
            counters.list_tables(),
            0,
            "the default database is only known once the database list is loaded, so the explorer \
             loads its tables instead of the manager guessing `None`"
        );
        assert_eq!(loaded_tables(&manager, cx, id, None, None), None);
        assert_eq!(loaded_tables(&manager, cx, id, Some("app"), None), None);
    }

    #[test]
    fn the_primary_database_resolves_from_the_profile_and_the_provider_default() {
        let mut profile = sample_profile("primary");
        assert!(is_primary_database(&profile, None, "app"));
        assert!(!is_primary_database(&profile, None, "analytics"));

        // Without a configured database the provider opens its own default, not the first
        // database the server happens to list.
        profile.database = None;
        assert!(is_primary_database(&profile, None, "postgres"));
        assert!(!is_primary_database(&profile, None, "score_rp"));

        profile.database = Some(String::new());
        assert!(is_primary_database(&profile, None, "postgres"));

        // A provider without a default falls back to the first listed database.
        profile.kind = ServiceKind::Kubernetes;
        let catalog = Catalog {
            databases: Loadable::Loaded(
                vec!["first".to_string(), "second".to_string()],
                std::time::Instant::now(),
            ),
            ..Catalog::default()
        };
        assert!(is_primary_database(&profile, Some(&catalog), "first"));
        assert!(!is_primary_database(&profile, Some(&catalog), "second"));
    }

    #[gpui_kit::test]
    fn secondary_database_connects_and_loads_tables_independently(cx: &mut TestAppContext) {
        let counters = Arc::new(Counters::default());
        let factory = Arc::new(MockFactory {
            counters: counters.clone(),
            gate: None,
        });
        let profile = sample_profile("secondary");
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });

        // The secondary database has no session until something asks for it.
        assert_eq!(
            manager.read_with(cx, |manager, _| manager.database_status(id, "analytics")),
            ConnectionStatus::Idle
        );
        assert!(
            manager.read_with(cx, |manager, _| manager
                .sql_for_database(id, Some("analytics"))
                .is_none()),
            "a database without a session has no SQL capability of its own"
        );

        manager.update(cx, |manager, cx| {
            manager.ensure_database_connected(id, "analytics".to_string(), cx);
            // A second request while the attempt is in flight must not open another connection.
            manager.ensure_database_connected(id, "analytics".to_string(), cx);
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager.database_status(id, "analytics") == ConnectionStatus::Ready
            })
        });

        assert_eq!(
            counters.opened_databases(),
            vec![Some("app".to_string()), Some("analytics".to_string())],
            "the secondary session opens on its own database, once"
        );
        assert_eq!(
            counters.connects(),
            2,
            "the primary connection is reused for the primary database"
        );

        // The primary database keeps using the primary session; each database has its own SQL
        // capability.
        assert!(manager.read_with(cx, |manager, _| {
            manager.sql_for_database(id, Some("app")).is_some()
                && manager.sql_for_database(id, Some("analytics")).is_some()
        }));

        // Tables are listed by the session of their own database and stored per database.
        manager.update(cx, |manager, cx| {
            manager.load_tables(id, Some("app".to_string()), None, cx);
            manager.load_tables(id, Some("analytics".to_string()), None, cx);
        });
        settle(cx, |cx| {
            loaded_tables(&manager, cx, id, Some("app"), None).is_some()
                && loaded_tables(&manager, cx, id, Some("analytics"), None).is_some()
        });
        assert_eq!(
            counters.list_tables(),
            2,
            "each database lists its own tables"
        );
        assert_eq!(
            manager.read_with(cx, |manager, _| {
                manager.catalog(id).map(|catalog| {
                    (
                        catalog.tables_in_database("app").len(),
                        catalog.tables_in_database("analytics").len(),
                    )
                })
            }),
            Some((1, 1)),
            "each database only completes its own relations"
        );

        // Expanding a database that already has a session does not open another one.
        manager.update(cx, |manager, cx| {
            manager.ensure_database_connected(id, "analytics".to_string(), cx);
        });
        assert_eq!(counters.connects(), 2);
    }

    #[gpui_kit::test]
    fn disconnect_all_releases_secondary_database_connections(cx: &mut TestAppContext) {
        let counters = Arc::new(Counters::default());
        let factory = Arc::new(MockFactory {
            counters: counters.clone(),
            gate: None,
        });
        let profile = sample_profile("secondary");
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| {
            manager.ensure_connected(id, cx);
            manager.ensure_database_connected(id, "analytics".to_string(), cx);
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager.is_connected(id)
                    && manager.database_status(id, "analytics") == ConnectionStatus::Ready
            })
        });
        assert_eq!(counters.connects(), 2);

        let tasks = manager.update(cx, |manager, cx| manager.disconnect_all(cx));
        assert_eq!(
            tasks.len(),
            2,
            "the primary session and the secondary database session both disconnect"
        );

        let finished = Arc::new(AtomicUsize::new(0));
        let finished_by_task = finished.clone();
        cx.spawn(async move |_| {
            for task in tasks {
                task.await.expect("the provider disconnects cleanly");
                finished_by_task.fetch_add(1, Ordering::SeqCst);
            }
        })
        .detach();

        settle(cx, |_| finished.load(Ordering::SeqCst) == 2);
        assert_eq!(counters.disconnects(), 2);
        assert_eq!(
            manager.read_with(cx, |manager, _| manager.database_status(id, "analytics")),
            ConnectionStatus::Idle,
            "the secondary session is dropped together with the primary one"
        );
        assert!(
            manager.read_with(cx, |manager, _| manager
                .sql_for_database(id, Some("analytics"))
                .is_none()),
            "no provider of a secondary database survives the disconnect"
        );

        // A later request opens a fresh session instead of reusing the released provider.
        manager.update(cx, |manager, cx| {
            manager.ensure_database_connected(id, "analytics".to_string(), cx);
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager.database_status(id, "analytics") == ConnectionStatus::Ready
            })
        });
        assert_eq!(counters.connects(), 3);
    }

    #[gpui_kit::test]
    fn unknown_host_key_emits_event_clears_connecting_and_allows_retry(cx: &mut TestAppContext) {
        let counters = Arc::new(Counters::default());
        let attempts = Arc::new(AtomicUsize::new(0));
        let host_key = SshHostKey {
            host: "bastion.internal".to_string(),
            port: 2222,
            algorithm: "ssh-ed25519".to_string(),
            fingerprint_sha256: "SHA256:test-fingerprint".to_string(),
            public_key_openssh: "ssh-ed25519 AAAA".to_string(),
        };
        let factory = Arc::new(HostKeyFactory {
            counters: counters.clone(),
            attempts: attempts.clone(),
            host_key: host_key.clone(),
        });
        let profile = sample_profile("host-key");
        let id = profile.id;
        let (profiles, manager) = build(cx, vec![profile], factory);

        let events = Rc::new(RefCell::new(Vec::new()));
        let recorded = events.clone();
        let _subscription = profiles.update(cx, |_, cx| {
            cx.subscribe(&manager, move |_, _, event: &ConnectionEvent, _| {
                recorded.borrow_mut().push(event.clone());
            })
        });

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                matches!(manager.status(id), ConnectionStatus::Failed(_))
            })
        });
        assert!(
            !manager.read_with(cx, |manager, _| manager.is_connecting(id)),
            "a host key failure must not leave the session stuck in Connecting"
        );

        let recorded = events.borrow();
        assert!(
            recorded.contains(&ConnectionEvent::HostKeyUnknown {
                profile_id: id,
                database: None,
                host_key: host_key.clone(),
            }),
            "the manager must emit the structured unknown host key event"
        );
        assert!(
            recorded.contains(&ConnectionEvent::StateChanged(id)),
            "the failed state is still announced through StateChanged"
        );
        drop(recorded);

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "a failed host key attempt can be retried after trusting the key"
        );
    }

    #[gpui_kit::test]
    fn unknown_host_key_on_secondary_database_reports_the_database(cx: &mut TestAppContext) {
        let counters = Arc::new(Counters::default());
        let attempts = Arc::new(AtomicUsize::new(0));
        let host_key = SshHostKey {
            host: "bastion.internal".to_string(),
            port: 2222,
            algorithm: "ssh-ed25519".to_string(),
            fingerprint_sha256: "SHA256:test-fingerprint".to_string(),
            public_key_openssh: "ssh-ed25519 AAAA".to_string(),
        };
        let factory = Arc::new(HostKeyFactory {
            counters: counters.clone(),
            attempts: attempts.clone(),
            host_key: host_key.clone(),
        });
        let profile = sample_profile("host-key-database");
        let id = profile.id;
        let (profiles, manager) = build(cx, vec![profile], factory);

        let events = Rc::new(RefCell::new(Vec::new()));
        let recorded = events.clone();
        let _subscription = profiles.update(cx, |_, cx| {
            cx.subscribe(&manager, move |_, _, event: &ConnectionEvent, _| {
                recorded.borrow_mut().push(event.clone());
            })
        });

        manager.update(cx, |manager, cx| {
            manager.ensure_database_connected(id, "analytics".to_string(), cx);
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                matches!(
                    manager.database_status(id, "analytics"),
                    ConnectionStatus::Failed(_)
                )
            })
        });

        assert!(
            events.borrow().contains(&ConnectionEvent::HostKeyUnknown {
                profile_id: id,
                database: Some("analytics".to_string()),
                host_key,
            }),
            "the database session failure carries its database name"
        );

        manager.update(cx, |manager, cx| {
            manager.ensure_database_connected(id, "analytics".to_string(), cx);
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager.database_status(id, "analytics") == ConnectionStatus::Ready
            })
        });
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[gpui_kit::test]
    fn editing_a_failed_profile_retries_the_connection(cx: &mut TestAppContext) {
        let counters = Arc::new(Counters::default());
        let attempts = Arc::new(AtomicUsize::new(0));
        let factory = Arc::new(RetryFactory {
            counters: counters.clone(),
            attempts: attempts.clone(),
        });
        let profile = sample_profile("retry");
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            matches!(
                manager.read_with(cx, |manager, _| manager.status(id)),
                ConnectionStatus::Failed(_)
            )
        });
        assert!(matches!(
            manager.read_with(cx, |manager, _| manager.status(id)),
            ConnectionStatus::Failed(_)
        ));

        // Editing a failed profile is the natural way to retry it, so the session must count as
        // active even though it never reached `Ready`.
        manager.update(cx, |manager, cx| manager.invalidate_profile(id, true, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });

        assert!(
            manager.read_with(cx, |manager, _| manager.is_connected(id)),
            "the edited profile reconnects instead of staying failed"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(counters.connects(), 2);
    }

    #[gpui_kit::test]
    fn editing_profile_closes_a_secondary_only_session_without_connecting_the_primary(
        cx: &mut TestAppContext,
    ) {
        let counters = Arc::new(Counters::default());
        let factory = Arc::new(MockFactory {
            counters: counters.clone(),
            gate: None,
        });
        let profile = sample_profile("secondary");
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| {
            manager.ensure_database_connected(id, "score_rp".to_string(), cx);
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager.database_status(id, "score_rp") == ConnectionStatus::Ready
            })
        });
        assert_eq!(
            manager.read_with(cx, |manager, _| manager.status(id)),
            ConnectionStatus::Idle,
            "only the secondary database session was opened"
        );
        assert!(
            manager.read_with(cx, |manager, _| manager.has_live_session(id)),
            "the secondary session counts as a live session"
        );
        assert_eq!(counters.connects(), 1);

        manager.update(cx, |manager, cx| manager.invalidate_profile(id, true, cx));
        settle(cx, |_| counters.disconnects() == 1);

        assert_eq!(
            manager.read_with(cx, |manager, _| manager.database_status(id, "score_rp")),
            ConnectionStatus::Idle,
            "editing the profile closes the secondary database session"
        );
        assert_eq!(
            manager.read_with(cx, |manager, _| manager.status(id)),
            ConnectionStatus::Idle,
            "editing the profile must not connect a primary session that was idle"
        );
        assert!(
            !manager.read_with(cx, |manager, _| manager.has_live_session(id)),
            "no session of the edited connection remains live"
        );
        assert_eq!(
            counters.connects(),
            1,
            "editing the profile disconnects the secondary session without reconnecting anything"
        );
        assert_eq!(
            counters.opened_databases(),
            vec![Some("score_rp".to_string())]
        );
    }

    #[gpui_kit::test]
    fn resource_roots_and_children_load_once_and_refresh_independently(cx: &mut TestAppContext) {
        let counters = Arc::new(ResourceCounters::default());
        let factory = Arc::new(ResourceFactory {
            counters: counters.clone(),
            fail: false,
        });
        let profile = cluster_profile("cluster");
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });

        assert!(
            manager.read_with(cx, |manager, _| manager.resources(id).is_some()),
            "the session exposes the resource capability"
        );
        assert!(
            manager.read_with(cx, |manager, _| manager.logs(id).is_some()),
            "the session exposes the log capability"
        );

        manager.update(cx, |manager, cx| manager.load_resource_roots(id, cx));
        settle(cx, |cx| {
            manager
                .read_with(cx, |manager, _| {
                    manager
                        .catalog(id)
                        .and_then(|catalog| catalog.resource_roots().data().cloned())
                })
                .is_some()
        });
        let roots = manager.read_with(cx, |manager, _| {
            manager
                .catalog(id)
                .and_then(|catalog| catalog.resource_roots().data().cloned())
        });
        assert_eq!(
            roots.as_ref().map(|roots| roots.len()),
            Some(2),
            "the root kinds are flattened into one namespace list"
        );
        manager.update(cx, |manager, cx| manager.load_resource_roots(id, cx));
        assert_eq!(
            counters.roots.load(Ordering::SeqCst),
            1,
            "a loaded root list is not fetched again"
        );

        let namespace = "payments".to_string();
        let kind = ResourceKind::Pod;
        manager.update(cx, |manager, cx| {
            manager.load_resources(id, namespace.clone(), kind.clone(), cx)
        });
        settle(cx, |cx| {
            manager
                .read_with(cx, |manager, _| {
                    manager
                        .catalog(id)
                        .and_then(|catalog| {
                            catalog.resource_children("payments", &ResourceKind::Pod)
                        })
                        .and_then(Loadable::data)
                        .cloned()
                })
                .is_some()
        });
        manager.update(cx, |manager, cx| {
            manager.load_resources(id, namespace.clone(), kind.clone(), cx)
        });
        assert_eq!(
            counters.lists.load(Ordering::SeqCst),
            1,
            "a loaded child list is not fetched again"
        );
        assert!(
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .is_some_and(|catalog| catalog.supports_resources)
            }),
            "the catalog records the live provider capability"
        );

        manager.update(cx, |manager, cx| {
            manager.refresh(
                id,
                CatalogScope::ResourceKind {
                    namespace: namespace.clone(),
                    kind: kind.clone(),
                },
                cx,
            )
        });
        settle(cx, |_| counters.lists.load(Ordering::SeqCst) == 2);
        assert_eq!(
            counters.roots.load(Ordering::SeqCst),
            1,
            "refreshing one kind keeps the namespace list"
        );

        manager.update(cx, |manager, cx| manager.refresh(id, CatalogScope::All, cx));
        settle(cx, |_| counters.roots.load(Ordering::SeqCst) == 2);
        assert!(
            manager.read_with(cx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .resource_children("payments", &ResourceKind::Pod)
                        .is_none()
                })
            }),
            "a full refresh drops the children stored below the roots"
        );
    }

    #[gpui_kit::test]
    fn failed_resource_lists_need_an_explicit_refresh(cx: &mut TestAppContext) {
        let counters = Arc::new(ResourceCounters::default());
        let factory = Arc::new(ResourceFactory {
            counters: counters.clone(),
            fail: true,
        });
        let profile = cluster_profile("cluster");
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });

        manager.update(cx, |manager, cx| manager.load_resource_roots(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .is_some_and(|catalog| catalog.resource_roots().error().is_some())
            })
        });
        assert_eq!(counters.roots.load(Ordering::SeqCst), 1);

        // Event-driven reloads call the same entry point; a failed list must not re-enter
        // `Loading`, otherwise a persistent server failure loops forever.
        manager.update(cx, |manager, cx| manager.load_resource_roots(id, cx));
        assert_eq!(
            counters.roots.load(Ordering::SeqCst),
            1,
            "a failed root list is not fetched automatically again"
        );
        assert!(
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .is_some_and(|catalog| matches!(catalog.resource_roots(), Loadable::Failed(_)))
            }),
            "the failed root list keeps its error"
        );

        let namespace = "payments".to_string();
        let kind = ResourceKind::Pod;
        manager.update(cx, |manager, cx| {
            manager.load_resources(id, namespace.clone(), kind.clone(), cx)
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.resource_children("payments", &ResourceKind::Pod))
                    .is_some_and(|entry| entry.error().is_some())
            })
        });
        assert_eq!(counters.lists.load(Ordering::SeqCst), 1);
        manager.update(cx, |manager, cx| {
            manager.load_resources(id, namespace.clone(), kind.clone(), cx)
        });
        assert_eq!(
            counters.lists.load(Ordering::SeqCst),
            1,
            "a failed child list is not fetched automatically again"
        );

        // The inline error retries through `refresh`, which clears the failed entry first.
        manager.update(cx, |manager, cx| {
            manager.refresh(id, CatalogScope::ResourceRoots, cx)
        });
        settle(cx, |_| counters.roots.load(Ordering::SeqCst) == 2);
    }

    const ADMIN_KINDS: &[AdminObjectKind] = &[
        AdminObjectKind::Roles,
        AdminObjectKind::Tablespaces,
        AdminObjectKind::DatabasePrincipals,
    ];

    #[derive(Default)]
    struct AdminCounters {
        connects: AtomicUsize,
        calls: std::sync::Mutex<Vec<(Option<String>, AdminObjectKind)>>,
        completed: AtomicUsize,
        fail: AtomicBool,
    }

    impl AdminCounters {
        fn calls(&self) -> Vec<(Option<String>, AdminObjectKind)> {
            self.calls.lock().expect("admin counters lock").clone()
        }
    }

    struct AdminConnection {
        profile_id: uuid::Uuid,
        database: Option<String>,
        read_only: bool,
        counters: Arc<AdminCounters>,
        gate: Option<Arc<Semaphore>>,
    }

    #[async_trait]
    impl kestrel_core::ConnectionProvider for AdminConnection {
        fn id(&self) -> uuid::Uuid {
            self.profile_id
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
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

        fn as_sql(self: Arc<Self>) -> Option<Arc<dyn kestrel_core::SqlProvider>> {
            Some(self)
        }

        fn as_sql_admin(self: Arc<Self>) -> Option<Arc<dyn SqlAdminProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl kestrel_core::SqlProvider for AdminConnection {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["app".to_string(), "analytics".to_string()])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            Ok(Vec::new())
        }

        async fn describe_table(
            &self,
            _table: &TableRef,
        ) -> CoreResult<Vec<kestrel_core::ColumnMeta>> {
            Ok(Vec::new())
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }
    }

    #[async_trait]
    impl SqlAdminProvider for AdminConnection {
        fn admin_object_kinds(&self) -> &'static [AdminObjectKind] {
            ADMIN_KINDS
        }

        async fn list_admin_objects(&self, kind: AdminObjectKind) -> CoreResult<AdminObjectList> {
            if let Some(gate) = &self.gate {
                let permit = gate
                    .acquire()
                    .await
                    .map_err(|err| CoreError::Internal(err.to_string()))?;
                permit.forget();
            }
            self.counters
                .calls
                .lock()
                .expect("admin counters lock")
                .push((self.database.clone(), kind));
            let result = if self.counters.fail.load(Ordering::SeqCst) {
                Err(CoreError::Connection("admin query failed".to_string()))
            } else {
                let objects = match kind {
                    AdminObjectKind::Roles => vec![AdminObject::Role(RoleInfo {
                        name: "analyst".to_string(),
                        comment: None,
                        attributes: RoleAttributes {
                            can_login: true,
                            ..RoleAttributes::default()
                        },
                        is_system: false,
                    })],
                    AdminObjectKind::Tablespaces => vec![AdminObject::Tablespace(TablespaceInfo {
                        name: "fast".to_string(),
                        owner: "postgres".to_string(),
                        location: Some("/data".to_string()),
                        comment: None,
                    })],
                    AdminObjectKind::DatabasePrincipals => {
                        vec![AdminObject::Principal(PrincipalInfo {
                            name: "app_user".to_string(),
                            type_code: "S".to_string(),
                            type_desc: "SQL_USER".to_string(),
                            is_role: false,
                            is_fixed: false,
                            is_disabled: false,
                            default_database: None,
                            default_schema: None,
                            login_name: None,
                            owner: None,
                        })]
                    }
                    _ => Vec::new(),
                };
                Ok(AdminObjectList {
                    objects,
                    partial: false,
                })
            };
            self.counters.completed.fetch_add(1, Ordering::SeqCst);
            result
        }
    }

    struct AdminFactory {
        counters: Arc<AdminCounters>,
        gate: Option<Arc<Semaphore>>,
    }

    #[async_trait]
    impl ProviderFactory for AdminFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &kestrel_core::ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn kestrel_core::ConnectionProvider>> {
            self.counters.connects.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(AdminConnection {
                profile_id: profile.id,
                database: profile.database.clone(),
                read_only: profile.read_only,
                counters: self.counters.clone(),
                gate: self.gate.clone(),
            }))
        }
    }

    #[test]
    fn admin_catalog_entries_clear_with_scope() {
        let mut catalog = Catalog::default();
        let entry = || {
            Loadable::Loaded(
                Arc::new(AdminObjectList {
                    objects: Vec::new(),
                    partial: false,
                }),
                std::time::Instant::now(),
            )
        };
        catalog
            .admin_objects
            .insert((None, AdminObjectKind::Roles), entry());
        catalog
            .admin_objects
            .insert((None, AdminObjectKind::Tablespaces), entry());
        catalog.admin_objects.insert(
            (Some("app".to_string()), AdminObjectKind::DatabasePrincipals),
            entry(),
        );
        catalog.admin_objects.insert(
            (
                Some("other".to_string()),
                AdminObjectKind::DatabasePrincipals,
            ),
            entry(),
        );

        catalog.clear_scope(&CatalogScope::AdminObjects {
            database: None,
            kind: AdminObjectKind::Roles,
        });
        assert!(
            !catalog
                .admin_objects
                .contains_key(&(None, AdminObjectKind::Roles))
        );
        assert!(
            catalog
                .admin_objects
                .contains_key(&(None, AdminObjectKind::Tablespaces))
        );

        catalog.clear_scope(&CatalogScope::Tables {
            database: Some("app".to_string()),
            schema: None,
        });
        assert!(
            !catalog
                .admin_objects
                .contains_key(&(Some("app".to_string()), AdminObjectKind::DatabasePrincipals))
        );
        assert!(catalog.admin_objects.contains_key(&(
            Some("other".to_string()),
            AdminObjectKind::DatabasePrincipals
        )));

        catalog.clear_scope(&CatalogScope::Databases);
        assert!(!catalog.admin_objects.contains_key(&(
            Some("other".to_string()),
            AdminObjectKind::DatabasePrincipals
        )));
        assert!(
            catalog
                .admin_objects
                .contains_key(&(None, AdminObjectKind::Tablespaces))
        );

        catalog.clear_scope(&CatalogScope::All);
        assert!(catalog.admin_objects.is_empty());
    }

    #[gpui_kit::test]
    fn admin_catalog_loads_once_per_kind_and_database_session(cx: &mut TestAppContext) {
        let counters = Arc::new(AdminCounters::default());
        let factory = Arc::new(AdminFactory {
            counters: counters.clone(),
            gate: None,
        });
        let profile = sample_profile("admin");
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });
        assert!(
            counters.calls().is_empty(),
            "connecting must not load administration objects"
        );
        assert!(
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .is_some_and(|catalog| catalog.admin_kinds == ADMIN_KINDS)
                    && manager.sql_admin_for_database(id, None).is_some()
                    && manager
                        .sql_admin_for_database(id, Some("analytics"))
                        .is_none()
            }),
            "the session records the provider's admin kinds and exposes the admin capability"
        );

        manager.update(cx, |manager, cx| {
            manager.load_admin_objects(id, None, AdminObjectKind::Roles, cx);
            manager.load_admin_objects(id, None, AdminObjectKind::Roles, cx);
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.admin_objects(None, AdminObjectKind::Roles))
                    .is_some_and(Loadable::is_loaded)
            })
        });
        assert_eq!(
            counters.calls(),
            vec![(Some("app".to_string()), AdminObjectKind::Roles)]
        );
        manager.update(cx, |manager, cx| {
            manager.load_admin_objects(
                id,
                Some("app".to_string()),
                AdminObjectKind::DatabasePrincipals,
                cx,
            );
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| {
                        catalog.admin_objects(Some("app"), AdminObjectKind::DatabasePrincipals)
                    })
                    .is_some_and(Loadable::is_loaded)
            })
        });
        assert_eq!(
            counters.calls().last(),
            Some(&(Some("app".to_string()), AdminObjectKind::DatabasePrincipals))
        );

        // A secondary database is served through its own session, not the primary profile's.
        manager.update(cx, |manager, cx| {
            manager.ensure_database_connected(id, "analytics".to_string(), cx);
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager.database_status(id, "analytics") == ConnectionStatus::Ready
            })
        });
        assert!(manager.read_with(cx, |manager, _| {
            manager
                .sql_admin_for_database(id, Some("analytics"))
                .is_some()
        }));
        manager.update(cx, |manager, cx| {
            manager.load_admin_objects(
                id,
                Some("analytics".to_string()),
                AdminObjectKind::DatabasePrincipals,
                cx,
            );
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| {
                        catalog
                            .admin_objects(Some("analytics"), AdminObjectKind::DatabasePrincipals)
                    })
                    .is_some_and(Loadable::is_loaded)
            })
        });
        assert_eq!(
            counters.calls().last(),
            Some(&(
                Some("analytics".to_string()),
                AdminObjectKind::DatabasePrincipals
            ))
        );
        let calls_before = counters.calls().len();
        manager.update(cx, |manager, cx| {
            manager.load_admin_objects(
                id,
                Some("analytics".to_string()),
                AdminObjectKind::DatabasePrincipals,
                cx,
            );
        });
        assert_eq!(counters.calls().len(), calls_before);
    }

    #[gpui_kit::test]
    fn stale_admin_generation_is_dropped_and_reconnect_reloads(cx: &mut TestAppContext) {
        let counters = Arc::new(AdminCounters::default());
        let gate = Arc::new(Semaphore::new(0));
        let factory = Arc::new(AdminFactory {
            counters: counters.clone(),
            gate: Some(gate.clone()),
        });
        let profile = sample_profile("stale-admin");
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });

        manager.update(cx, |manager, cx| {
            manager.load_admin_objects(id, None, AdminObjectKind::Roles, cx);
        });
        assert!(manager.read_with(cx, |manager, _| {
            manager
                .catalog(id)
                .and_then(|catalog| catalog.admin_objects(None, AdminObjectKind::Roles))
                .is_some_and(Loadable::is_loading)
        }));

        manager.update(cx, |manager, cx| manager.disconnect(id, cx));
        assert!(manager.read_with(cx, |manager, _| {
            manager.catalog(id).is_some_and(|catalog| {
                catalog.admin_kinds.is_empty() && catalog.admin_objects.is_empty()
            })
        }));

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });
        assert!(manager.read_with(cx, |manager, _| {
            manager
                .catalog(id)
                .is_some_and(|catalog| catalog.admin_kinds == ADMIN_KINDS)
        }));

        gate.add_permits(1);
        settle(cx, |_| counters.completed.load(Ordering::SeqCst) == 1);
        assert!(
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.admin_objects(None, AdminObjectKind::Roles))
                    .is_none()
            }),
            "a stale admin result must be dropped after reconnect"
        );

        gate.add_permits(1);
        manager.update(cx, |manager, cx| {
            manager.load_admin_objects(id, None, AdminObjectKind::Roles, cx);
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.admin_objects(None, AdminObjectKind::Roles))
                    .is_some_and(Loadable::is_loaded)
            })
        });
        assert_eq!(counters.calls().len(), 2);
    }

    #[gpui_kit::test]
    fn failed_admin_kind_needs_an_explicit_refresh(cx: &mut TestAppContext) {
        let counters = Arc::new(AdminCounters::default());
        counters.fail.store(true, Ordering::SeqCst);
        let factory = Arc::new(AdminFactory {
            counters: counters.clone(),
            gate: None,
        });
        let profile = sample_profile("failed-admin");
        let id = profile.id;
        let (_, manager) = build(cx, vec![profile], factory);

        manager.update(cx, |manager, cx| manager.ensure_connected(id, cx));
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| manager.is_connected(id))
        });

        manager.update(cx, |manager, cx| {
            manager.load_databases(id, cx);
            manager.load_admin_objects(id, None, AdminObjectKind::Roles, cx);
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog.databases().is_loaded()
                        && catalog
                            .admin_objects(None, AdminObjectKind::Roles)
                            .is_some_and(|entry| entry.error().is_some())
                })
            })
        });
        assert_eq!(counters.calls().len(), 1);

        manager.update(cx, |manager, cx| {
            manager.load_admin_objects(id, None, AdminObjectKind::Roles, cx);
        });
        assert_eq!(
            counters.calls().len(),
            1,
            "a failed admin kind is not retried automatically"
        );

        counters.fail.store(false, Ordering::SeqCst);
        manager.update(cx, |manager, cx| {
            manager.refresh(
                id,
                CatalogScope::AdminObjects {
                    database: None,
                    kind: AdminObjectKind::Roles,
                },
                cx,
            );
        });
        settle(cx, |cx| {
            manager.read_with(cx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.admin_objects(None, AdminObjectKind::Roles))
                    .is_some_and(Loadable::is_loaded)
            })
        });
        assert_eq!(counters.calls().len(), 2);
    }
}
