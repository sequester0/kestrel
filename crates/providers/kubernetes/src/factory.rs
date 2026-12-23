//! [`ProviderFactory`] for Kubernetes profiles.

use std::sync::Arc;

use async_trait::async_trait;
use kestrel_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreError, CoreResult, ProfileField,
    ProviderFactory, SecretStore, ServiceKind, ShellContext,
};

use crate::config;
use crate::provider::KubeProvider;

/// Creates read-only Kubernetes providers for [`ServiceKind::Kubernetes`] profiles.
#[derive(Debug, Default, Clone, Copy)]
pub struct KubeProviderFactory;

#[async_trait]
impl ProviderFactory for KubeProviderFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Kubernetes
    }

    fn suggestions(
        &self,
        field: ProfileField,
        draft: &ConnectionProfile,
    ) -> CoreResult<Vec<String>> {
        if field != ProfileField::KubeContext || draft.kind != ServiceKind::Kubernetes {
            return Ok(Vec::new());
        }

        let path = match &draft.auth {
            AuthMethod::Kubeconfig { path, .. } => path.as_deref(),
            _ => None,
        };
        config::list_kubeconfig_contexts(path)
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        if profile.kind != ServiceKind::Kubernetes {
            return Err(CoreError::InvalidProfile(format!(
                "the Kubernetes provider cannot connect {} profiles",
                profile.kind.label()
            )));
        }

        let connection = config::connect(profile, secrets.as_ref()).await?;
        Ok(Arc::new(KubeProvider::new(
            profile.id,
            connection.client,
            connection.default_namespace,
        )))
    }

    fn shell_context(
        &self,
        profile: &ConnectionProfile,
        secrets: &dyn SecretStore,
        namespace: Option<&str>,
    ) -> CoreResult<ShellContext> {
        crate::shell::build_shell_context(profile, secrets, namespace)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use kestrel_core::{Environment, InMemorySecretStore, SecretKey};
    use tempfile::NamedTempFile;
    use uuid::Uuid;

    use super::*;

    const KUBECONFIG: &str = r#"
apiVersion: v1
kind: Config
clusters:
  - name: local
    cluster:
      server: https://127.0.0.1:6443
users:
  - name: dev
    user:
      token: token
contexts:
  - name: alpha
    context:
      cluster: local
      user: dev
      namespace: alpha
  - name: beta
    context:
      cluster: local
      user: dev
"#;

    fn temp_kubeconfig() -> NamedTempFile {
        let mut file = NamedTempFile::new().expect("temp file");
        file.write_all(KUBECONFIG.as_bytes())
            .expect("write kubeconfig");
        file
    }

    fn profile(path: Option<&str>) -> ConnectionProfile {
        ConnectionProfile::new(
            "cluster",
            ServiceKind::Kubernetes,
            Environment::Dev,
            "",
            AuthMethod::Kubeconfig {
                path: path.map(str::to_string),
                context: "alpha".to_string(),
            },
        )
    }

    #[test]
    fn factory_kind_is_kubernetes() {
        assert_eq!(KubeProviderFactory.kind(), ServiceKind::Kubernetes);
    }

    #[test]
    fn suggests_contexts_from_the_draft_kubeconfig() {
        let file = temp_kubeconfig();
        let draft = profile(file.path().to_str());

        let contexts = KubeProviderFactory
            .suggestions(ProfileField::KubeContext, &draft)
            .expect("suggestions");
        assert_eq!(contexts, vec!["alpha", "beta"]);
    }

    #[test]
    fn kube_context_suggestions_are_empty_for_other_fields() {
        let file = temp_kubeconfig();
        let draft = profile(file.path().to_str());

        let suggestions = KubeProviderFactory
            .suggestions(ProfileField::Database, &draft)
            .expect("suggestions");
        assert!(suggestions.is_empty());
    }

    #[test]
    fn kube_context_suggestions_are_empty_for_other_service_kinds() {
        let mut draft = profile(None);
        draft.kind = ServiceKind::Postgres;

        let suggestions = KubeProviderFactory
            .suggestions(ProfileField::KubeContext, &draft)
            .expect("suggestions");
        assert!(suggestions.is_empty());
    }

    #[tokio::test]
    async fn connects_through_the_factory() {
        let file = temp_kubeconfig();
        let draft = profile(file.path().to_str());
        let secrets = Arc::new(InMemorySecretStore::new());

        let provider = KubeProviderFactory
            .connect(&draft, secrets)
            .await
            .expect("provider");
        assert_eq!(provider.id(), draft.id);
        assert_eq!(provider.kind(), ServiceKind::Kubernetes);
        assert!(provider.read_only());
    }

    #[tokio::test]
    async fn rejects_non_kubernetes_profiles() {
        let mut draft = profile(None);
        draft.kind = ServiceKind::Redis;
        draft.auth = AuthMethod::Credentials {
            username: String::new(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        };

        let err = match KubeProviderFactory
            .connect(&draft, Arc::new(InMemorySecretStore::new()))
            .await
        {
            Ok(_) => panic!("non-Kubernetes profiles must be rejected"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::InvalidProfile(_)));
    }
}
