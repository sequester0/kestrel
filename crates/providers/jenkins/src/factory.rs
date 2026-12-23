//! [`ProviderFactory`] for Jenkins CI connections.

use std::sync::Arc;

use async_trait::async_trait;
use kestrel_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreResult, ProviderFactory, SecretStore,
    ServiceKind,
};
use kestrel_provider_http::HttpTarget;

use crate::provider::JenkinsProvider;

/// Creates [`JenkinsProvider`] instances for [`ServiceKind::Jenkins`] profiles.
#[derive(Debug, Default, Clone, Copy)]
pub struct JenkinsProviderFactory;

impl JenkinsProviderFactory {
    /// Creates the factory.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ProviderFactory for JenkinsProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Jenkins
    }

    fn supports(&self, profile: &ConnectionProfile) -> bool {
        profile.kind == ServiceKind::Jenkins && matches!(profile.auth, AuthMethod::ApiToken { .. })
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let target = HttpTarget::from_profile(profile, secrets.as_ref())?;
        Ok(Arc::new(JenkinsProvider::new(
            profile.id,
            profile.read_only,
            target,
        )?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{CoreError, Environment, InMemorySecretStore, SecretKey};
    use uuid::Uuid;

    fn token_profile(read_only: bool) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "ci",
            ServiceKind::Jenkins,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::ApiToken {
                username: Some("ci".to_string()),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.port = Some(1);
        profile.read_only = read_only;
        profile
    }

    #[test]
    fn factory_supports_jenkins_token_profiles() {
        let factory = JenkinsProviderFactory::new();
        assert_eq!(factory.kind(), ServiceKind::Jenkins);
        assert!(factory.supports(&token_profile(false)));

        let mut credentials = token_profile(false);
        credentials.auth = AuthMethod::Credentials {
            username: "ci".to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        };
        assert!(!factory.supports(&credentials));

        let mut minio = token_profile(false);
        minio.kind = ServiceKind::Minio;
        assert!(!factory.supports(&minio));
    }

    #[tokio::test]
    async fn factory_requires_the_stored_token_without_networking() {
        let factory = JenkinsProviderFactory::new();
        let err = match factory
            .connect(&token_profile(false), Arc::new(InMemorySecretStore::new()))
            .await
        {
            Ok(_) => panic!("missing token must be reported at connect time"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::SecretNotFound(_)));
    }
}
