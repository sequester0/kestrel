//! [`ProviderFactory`] for Redis connections.

use std::sync::Arc;

use async_trait::async_trait;
use kestrel_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreResult, ProviderFactory, SecretStore,
    ServiceKind,
};

use crate::config::RedisEndpoint;
use crate::provider::RedisProvider;

/// Creates [`RedisProvider`] instances for [`ServiceKind::Redis`] profiles.
#[derive(Debug, Default, Clone, Copy)]
pub struct RedisProviderFactory;

impl RedisProviderFactory {
    /// Creates the factory.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ProviderFactory for RedisProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Redis
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::Redis && matches!(profile.auth, AuthMethod::Credentials { .. })
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let endpoint = RedisEndpoint::from_profile(profile, secrets.as_ref())?;
        Ok(Arc::new(RedisProvider::new(
            profile.id,
            profile.read_only,
            endpoint,
        )))
    }
}
