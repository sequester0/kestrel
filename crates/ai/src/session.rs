//! Lazy, isolated read-only provider sessions for agent runs.
//!
//! The agent never borrows UI `ConnectionManager` handles: it clones the persisted profile,
//! forces `read_only = true`, optionally overrides the target database, and connects through
//! [`ProviderRegistry::connect`]. That keeps agent probes isolated from user console mutexes
//! (for example `PostgresProvider`/`MssqlProvider` execution locks) and guarantees every agent
//! session is read-only regardless of the original profile.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kestrel_core::{
    CiCdProvider, ConnectionProvider, CoreError, CoreResult, DocumentProvider, KeyValueProvider,
    LogStreamProvider, ObjectStorageProvider, ProviderRegistry, QueueProvider, ResourceProvider,
    ScopedConnection, SecretStore, SqlProvider,
};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

struct Session {
    connection: Arc<dyn ConnectionProvider>,
}

type SessionKey = (Uuid, Option<String>);
type SessionSlot = Arc<AsyncMutex<Option<Session>>>;

/// Cache of live agent-owned read-only sessions keyed by `(profile id, database)` for SQL
/// sessions and `(profile id, None)` for every other provider capability.
pub(crate) struct SessionCache {
    providers: Arc<ProviderRegistry>,
    secrets: Arc<dyn SecretStore>,
    slots: Mutex<HashMap<SessionKey, SessionSlot>>,
}

impl SessionCache {
    pub(crate) fn new(providers: Arc<ProviderRegistry>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            providers,
            secrets,
            slots: Mutex::new(HashMap::new()),
        }
    }

    fn slot_for(&self, key: SessionKey) -> SessionSlot {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slots
            .entry(key)
            .or_insert_with(|| Arc::new(AsyncMutex::new(None)))
            .clone()
    }

    /// Returns a cached connection for `key`, or connects a new read-only one.
    ///
    /// The global map lock is only held to look up/create the per-key slot. Connecting happens
    /// under the per-key lock, so one slow service never blocks sessions for other keys.
    async fn connection_for(
        &self,
        key: SessionKey,
        mut profile: kestrel_core::ConnectionProfile,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let slot = self.slot_for(key);
        let mut guard = slot.lock().await;
        if let Some(session) = guard.as_ref() {
            return Ok(session.connection.clone());
        }

        profile.read_only = true;
        let connection = self
            .providers
            .connect(&profile, self.secrets.clone())
            .await?;
        *guard = Some(Session {
            connection: connection.clone(),
        });
        Ok(connection)
    }

    /// Returns a cached read-only SQL provider for `scoped`, or connects a new one.
    ///
    /// An explicit `override_database` takes precedence over the connection's scoped database,
    /// which in turn takes precedence over the profile's default database.
    pub(crate) async fn sql_for(
        &self,
        scoped: &ScopedConnection,
        override_database: Option<&str>,
    ) -> CoreResult<Arc<dyn SqlProvider>> {
        let explicit_db = normalize_database(override_database);
        let scoped_db = normalize_database(scoped.database.as_deref());
        let target_db = explicit_db.or(scoped_db);
        let effective_db = target_db
            .clone()
            .or_else(|| normalize_database(scoped.profile.database.as_deref()));
        let key = (scoped.profile.id, effective_db);

        let mut profile = scoped.profile.clone();
        profile.read_only = true;
        if let Some(database) = target_db {
            profile.database = Some(database);
        }
        let connection = self.connection_for(key, profile).await?;
        connection.clone().as_sql().ok_or_else(|| {
            CoreError::Provider(format!(
                "connection `{}` does not support SQL",
                scoped.alias
            ))
        })
    }

    /// Returns a cached read-only RabbitMQ queue provider for `scoped`.
    pub(crate) async fn queue_for(
        &self,
        scoped: &ScopedConnection,
    ) -> CoreResult<Arc<dyn QueueProvider>> {
        let connection = self.connection_for_shared(scoped).await?;
        connection.clone().as_queue().ok_or_else(|| {
            CoreError::Provider(format!(
                "connection `{}` does not support queue diagnostics",
                scoped.alias
            ))
        })
    }

    /// Returns a cached read-only Kubernetes/generic resource provider for `scoped`.
    pub(crate) async fn resource_for(
        &self,
        scoped: &ScopedConnection,
    ) -> CoreResult<Arc<dyn ResourceProvider>> {
        let connection = self.connection_for_shared(scoped).await?;
        connection.clone().as_resources().ok_or_else(|| {
            CoreError::Provider(format!(
                "connection `{}` does not support resource browsing",
                scoped.alias
            ))
        })
    }

    /// Returns a cached read-only Redis key/value provider for `scoped`.
    pub(crate) async fn kv_for(
        &self,
        scoped: &ScopedConnection,
    ) -> CoreResult<Arc<dyn KeyValueProvider>> {
        let connection = self.connection_for_shared(scoped).await?;
        connection.clone().as_kv().ok_or_else(|| {
            CoreError::Provider(format!(
                "connection `{}` does not support key/value access",
                scoped.alias
            ))
        })
    }

    /// Returns a cached read-only document database provider for `scoped`.
    pub(crate) async fn document_for(
        &self,
        scoped: &ScopedConnection,
    ) -> CoreResult<Arc<dyn DocumentProvider>> {
        let connection = self.connection_for_shared(scoped).await?;
        connection.clone().as_document().ok_or_else(|| {
            CoreError::Provider(format!(
                "connection `{}` does not support document database access",
                scoped.alias
            ))
        })
    }

    /// Returns a cached read-only MinIO/S3 object storage provider for `scoped`.
    pub(crate) async fn bucket_for(
        &self,
        scoped: &ScopedConnection,
    ) -> CoreResult<Arc<dyn ObjectStorageProvider>> {
        let connection = self.connection_for_shared(scoped).await?;
        connection.clone().as_object().ok_or_else(|| {
            CoreError::Provider(format!(
                "connection `{}` does not support object storage",
                scoped.alias
            ))
        })
    }

    /// Returns a cached read-only CI/CD provider for `scoped`.
    pub(crate) async fn cicd_for(
        &self,
        scoped: &ScopedConnection,
    ) -> CoreResult<Arc<dyn CiCdProvider>> {
        let connection = self.connection_for_shared(scoped).await?;
        connection.clone().as_cicd().ok_or_else(|| {
            CoreError::Provider(format!(
                "connection `{}` does not support CI/CD inspection",
                scoped.alias
            ))
        })
    }

    /// Returns a cached read-only log stream provider for `scoped`.
    pub(crate) async fn logs_for(
        &self,
        scoped: &ScopedConnection,
    ) -> CoreResult<Arc<dyn LogStreamProvider>> {
        let connection = self.connection_for_shared(scoped).await?;
        connection.clone().as_logs().ok_or_else(|| {
            CoreError::Provider(format!(
                "connection `{}` does not support log streaming",
                scoped.alias
            ))
        })
    }

    async fn connection_for_shared(
        &self,
        scoped: &ScopedConnection,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let mut profile = scoped.profile.clone();
        profile.read_only = true;
        self.connection_for((scoped.profile.id, None), profile)
            .await
    }

    /// Disconnects every session opened during the agent run.
    pub(crate) async fn disconnect_all(&self) {
        let slots: Vec<SessionSlot> = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slots.drain().map(|(_, slot)| slot).collect()
        };
        for slot in slots {
            let session = slot.lock().await.take();
            if let Some(session) = session
                && let Err(err) = session.connection.disconnect().await
            {
                tracing::warn!(
                    error = %err,
                    "failed to disconnect an isolated agent session"
                );
            }
        }
    }
}

fn normalize_database(database: Option<&str>) -> Option<String> {
    database
        .map(str::trim)
        .filter(|database| !database.is_empty())
        .map(str::to_string)
}
