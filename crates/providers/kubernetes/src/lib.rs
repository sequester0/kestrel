//! Kubernetes provider for Kestrel.
//!
//! Phase 1b exposes cluster browsing and log streaming over the Kubernetes API and is read-only.
//! The crate is split into small, independently tested pieces:
//!
//! - [`config`] turns a [`kestrel_core::ConnectionProfile`] into a `kube` client configuration.
//! - [`factory`] implements [`kestrel_core::ProviderFactory`] and kube-context suggestions.
//! - [`provider`] implements the connection capability.
//! - [`resources`] lists namespaces, pods, deployments and services.
//! - [`inspect`] renders YAML manifests and `kubectl describe`-style text.
//! - [`logs`] streams pod logs and merges deployment logs by pod.

pub mod config;
pub mod factory;
pub mod inspect;
pub mod logs;
pub mod provider;
pub mod resources;
pub mod shell;

pub use config::{DEFAULT_NAMESPACE, KubeConnection, connect, list_kubeconfig_contexts};
pub use factory::KubeProviderFactory;
pub use provider::KubeProvider;
pub use resources::LIST_LIMIT;
pub use shell::build_shell_context;

#[cfg(test)]
mod live_tests {
    use std::sync::Arc;

    use kestrel_core::{
        AuthMethod, ConnectionProfile, Environment, InMemorySecretStore, ProviderFactory,
        ServiceKind,
    };

    use crate::KubeProviderFactory;

    /// Live smoke test against a real cluster.
    ///
    /// Run with `KESTREL_KUBE_CONTEXT=<context> cargo test -p kestrel-provider-kubernetes -- --ignored`.
    #[tokio::test]
    #[ignore = "requires a live Kubernetes cluster (set KESTREL_KUBE_CONTEXT)"]
    async fn live_kube_context_connects_and_lists_namespaces() {
        let context = match std::env::var("KESTREL_KUBE_CONTEXT") {
            Ok(context) if !context.trim().is_empty() => context,
            _ => return,
        };

        let profile = ConnectionProfile::new(
            "live-cluster",
            ServiceKind::Kubernetes,
            Environment::Dev,
            "",
            AuthMethod::Kubeconfig {
                path: None,
                context: context.trim().to_string(),
            },
        );
        let provider = KubeProviderFactory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .expect("live connection");
        assert!(provider.read_only());

        provider.test_connection().await.expect("apiserver version");

        let resources = provider.as_resources().expect("resource browsing");
        assert_eq!(
            resources.root_kinds(),
            &[kestrel_core::ResourceKind::Namespace]
        );
        let namespaces = resources
            .list(&kestrel_core::ResourceKind::Namespace, None)
            .await
            .expect("namespace list");
        assert!(
            namespaces
                .iter()
                .any(|namespace| namespace.reference.name == "default"),
            "a cluster always has a default namespace"
        );
    }
}
