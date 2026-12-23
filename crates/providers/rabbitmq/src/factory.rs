//! [`ProviderFactory`] for RabbitMQ management API connections.

use std::sync::Arc;

use async_trait::async_trait;
use kestrel_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreResult, ProviderFactory, SecretStore,
    ServiceKind,
};
use kestrel_provider_http::HttpTarget;

use crate::provider::RabbitMqProvider;

/// Creates [`RabbitMqProvider`] instances for [`ServiceKind::RabbitMq`] profiles.
#[derive(Debug, Default, Clone, Copy)]
pub struct RabbitMqProviderFactory;

impl RabbitMqProviderFactory {
    /// Creates the factory.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ProviderFactory for RabbitMqProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::RabbitMq
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::RabbitMq
            && matches!(profile.auth, AuthMethod::Credentials { .. })
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let target = HttpTarget::from_profile(profile, secrets.as_ref())?;
        Ok(Arc::new(RabbitMqProvider::new(
            profile.id,
            profile.read_only,
            target,
        )?))
    }
}
