//! MongoDB document database provider for Kestrel.
//!
//! The crate is split into small modules:
//!
//! - [`connect`] builds connection URIs in memory (credential injection and `authSource` happen
//!   before the driver parses the URI), parses driver options and applies the profile TLS mode.
//! - [`ejson`] contains JSON / Extended JSON conversion helpers shared with the demo provider.
//! - [`catalog`] lists databases, collections, document count estimates and indexes.
//! - [`query`] implements `find`, aggregation and document CRUD without ever dropping in-flight
//!   driver futures (RUST-937).
//! - [`error`] maps driver failures onto [`kestrel_core::CoreError`] while stripping embedded
//!   MongoDB URIs.

pub mod catalog;
pub mod connect;
pub mod ejson;
pub mod error;
pub mod query;

use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use kestrel_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreError, CoreResult, DocumentProvider,
    ProviderFactory, SecretStore, ServiceKind,
};
use mongodb::Client;
use mongodb::bson::doc;
use uuid::Uuid;

use crate::connect::ping_database;

/// Live MongoDB connection provider.
pub struct MongoDbProvider {
    pub(crate) id: Uuid,
    pub(crate) read_only: bool,
    pub(crate) client: Client,
    pub(crate) profile_database: Option<String>,
    pub(crate) auth_source: Option<String>,
}

impl MongoDbProvider {
    pub(crate) fn new(
        id: Uuid,
        read_only: bool,
        client: Client,
        profile_database: Option<String>,
        auth_source: Option<String>,
    ) -> Self {
        Self {
            id,
            read_only,
            client,
            profile_database,
            auth_source,
        }
    }
}

/// Runs a driver-backed operation on a detached Tokio task.
///
/// Dropping a `mongodb` driver future while it is still in flight is unsafe (RUST-937), so all
/// driver work is spawned and only the join handle is awaited. Dropping the caller's future
/// detaches the task and lets the driver operation finish cleanly.
pub(crate) async fn spawn_driver<T, F, Fut>(operation: F) -> CoreResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = CoreResult<T>> + Send + 'static,
{
    match tokio::spawn(operation()).await {
        Ok(result) => result,
        Err(join_error) => Err(CoreError::Internal(format!(
            "MongoDB operation task failed: {join_error}"
        ))),
    }
}

#[async_trait]
impl ConnectionProvider for MongoDbProvider {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::MongoDb
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        let database = ping_database(
            self.auth_source.as_deref(),
            self.profile_database.as_deref(),
        )
        .to_string();
        let client = self.client.clone();
        spawn_driver(move || async move {
            client
                .database(&database)
                .run_command(doc! { "ping": 1 })
                .await
                .map_err(error::map_error)?;
            Ok(())
        })
        .await
    }

    async fn disconnect(&self) -> CoreResult<()> {
        let client = self.client.clone();
        spawn_driver(move || async move {
            client.shutdown().immediate(true).await;
            Ok(())
        })
        .await
    }

    fn as_document(self: Arc<Self>) -> Option<Arc<dyn DocumentProvider>> {
        Some(self)
    }
}

/// Creates [`MongoDbProvider`] instances for MongoDB profiles.
#[derive(Debug, Default, Clone, Copy)]
pub struct MongoDbFactory;

impl MongoDbFactory {
    /// Creates the factory.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ProviderFactory for MongoDbFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::MongoDb
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::MongoDb
            && matches!(profile.auth, AuthMethod::Credentials { .. })
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let provider = connect::connect(profile, secrets.as_ref()).await?;
        Ok(provider)
    }
}

#[cfg(test)]
mod tests {
    use kestrel_core::{ConnectionProfile, Environment, InMemorySecretStore, SecretKey, TlsMode};

    use super::*;

    fn make_profile() -> ConnectionProfile {
        ConnectionProfile::new(
            "mongo",
            ServiceKind::MongoDb,
            Environment::Dev,
            "mongodb://127.0.0.1:1/app",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        )
    }

    #[tokio::test]
    async fn factory_connects_and_exposes_document_capability() {
        let profile = make_profile();
        let store = InMemorySecretStore::new();
        let key = profile.auth.secret_key().expect("secret key");
        store.set(key, "s3cret").unwrap();
        let provider = MongoDbFactory
            .connect(&profile, Arc::new(store))
            .await
            .expect("offline client");
        assert_eq!(provider.id(), profile.id);
        assert_eq!(provider.kind(), ServiceKind::MongoDb);
        assert_eq!(provider.read_only(), profile.read_only);
        assert!(provider.clone().as_document().is_some());
        assert!(provider.as_sql().is_none());
    }

    #[test]
    fn factory_supports_only_mongodb_credentials_profiles() {
        let factory = MongoDbFactory::new();
        assert_eq!(factory.kind(), ServiceKind::MongoDb);

        let mut profile = make_profile();
        assert!(factory.supports(&profile));

        profile.kind = ServiceKind::Postgres;
        assert!(!factory.supports(&profile));

        let mut profile = make_profile();
        profile.auth = AuthMethod::WindowsAuth;
        assert!(!factory.supports(&profile));

        let mut profile = make_profile();
        profile.tls = TlsMode::VerifyFull;
        assert!(profile.validate().is_ok());
    }
}
