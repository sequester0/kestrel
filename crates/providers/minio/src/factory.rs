//! [`ProviderFactory`] for MinIO / S3 compatible object storage.

use std::sync::Arc;

use async_trait::async_trait;
use kestrel_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreResult, ProviderFactory, SecretStore,
    ServiceKind,
};

use crate::config::MinioConfig;
use crate::provider::MinioProvider;

/// Creates [`MinioProvider`] instances for [`ServiceKind::Minio`] profiles.
#[derive(Debug, Default, Clone, Copy)]
pub struct MinioProviderFactory;

impl MinioProviderFactory {
    /// Creates the factory.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ProviderFactory for MinioProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Minio
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::Minio && matches!(profile.auth, AuthMethod::Credentials { .. })
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let config = MinioConfig::from_profile(profile, secrets.as_ref())?;
        Ok(Arc::new(MinioProvider::new(
            profile.id,
            profile.read_only,
            config,
        )?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{CoreError, Environment, InMemorySecretStore, SecretKey};
    use uuid::Uuid;

    fn credentials_profile(read_only: bool) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "minio",
            ServiceKind::Minio,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.port = Some(1);
        profile.read_only = read_only;
        profile
    }

    #[test]
    fn factory_supports_minio_credential_profiles() {
        let factory = MinioProviderFactory::new();
        assert_eq!(factory.kind(), ServiceKind::Minio);
        assert!(factory.supports(&credentials_profile(false)));

        let mut rabbit = credentials_profile(false);
        rabbit.kind = ServiceKind::RabbitMq;
        assert!(!factory.supports(&rabbit));

        let mut token = credentials_profile(false);
        token.auth = AuthMethod::ApiToken {
            username: None,
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        };
        assert!(!factory.supports(&token));
    }

    #[tokio::test]
    async fn factory_requires_the_stored_secret_without_networking() {
        let factory = MinioProviderFactory::new();
        let err = match factory
            .connect(
                &credentials_profile(false),
                Arc::new(InMemorySecretStore::new()),
            )
            .await
        {
            Ok(_) => panic!("missing secret must be reported at connect time"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::SecretNotFound(_)));
    }
}
