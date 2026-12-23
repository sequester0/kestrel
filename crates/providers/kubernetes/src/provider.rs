//! [`ConnectionProvider`] implementation for Kubernetes clusters.

use std::sync::Arc;

use async_trait::async_trait;
use kestrel_core::{
    ConnectionProvider, CoreError, CoreResult, LogStreamProvider, ResourceProvider, ServiceKind,
};
use uuid::Uuid;

/// Read-only Kubernetes connection backed by a `kube` client.
pub struct KubeProvider {
    id: Uuid,
    client: kube::Client,
    default_namespace: String,
}

impl KubeProvider {
    /// Creates a provider from a ready client and its default namespace.
    pub fn new(id: Uuid, client: kube::Client, default_namespace: impl Into<String>) -> Self {
        Self {
            id,
            client,
            default_namespace: default_namespace.into(),
        }
    }

    /// Shared API client used by the capability implementations.
    pub(crate) fn client(&self) -> &kube::Client {
        &self.client
    }

    /// Namespace used when a caller does not specify one.
    pub(crate) fn default_namespace(&self) -> &str {
        &self.default_namespace
    }
}

#[async_trait]
impl ConnectionProvider for KubeProvider {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Kubernetes
    }

    fn read_only(&self) -> bool {
        // Phase 1b only browses the cluster and streams logs; no write API is exposed.
        true
    }

    async fn test_connection(&self) -> CoreResult<()> {
        self.client
            .apiserver_version()
            .await
            .map(|_| ())
            .map_err(|err| map_kube_error("failed to reach the Kubernetes API server", err))
    }

    async fn disconnect(&self) -> CoreResult<()> {
        Ok(())
    }

    fn as_logs(self: Arc<Self>) -> Option<Arc<dyn LogStreamProvider>> {
        Some(self)
    }

    fn as_resources(self: Arc<Self>) -> Option<Arc<dyn ResourceProvider>> {
        Some(self)
    }
}

/// Maps a `kube` error onto the closest [`CoreError`] variant.
///
/// Authentication and authorization failures keep a distinct variant so the UI can suggest
/// checking credentials instead of the network.
pub(crate) fn map_kube_error(context: &str, err: kube::Error) -> CoreError {
    match &err {
        kube::Error::Api(response) if response.code == 401 || response.code == 403 => {
            CoreError::Auth(format!("{context}: {}", response.message))
        }
        _ => CoreError::Connection(format!("{context}: {err}")),
    }
}
