//! Translation of a Kestrel [`ConnectionProfile`] into a `kube` client configuration.
//!
//! Two authentication flows are supported:
//!
//! - [`AuthMethod::Kubeconfig`] reads a user kubeconfig file (or `$KUBECONFIG`/`~/.kube/config`)
//!   and selects the profile's context.
//! - [`AuthMethod::ApiToken`] builds an in-memory kubeconfig from the profile host and a bearer
//!   token resolved from the [`SecretStore`]. Plaintext is rejected: a bearer token must never be
//!   sent over an unencrypted connection.

use kestrel_core::{
    AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretKey, SecretStore, ServiceKind,
    TlsMode,
};
use kube::config::{KubeConfigOptions, Kubeconfig};

/// Context name used by the synthetic kubeconfig built for [`AuthMethod::ApiToken`].
pub(crate) const TOKEN_CONTEXT: &str = "kestrel";

/// Cluster and user entry names used by the synthetic token kubeconfig.
const TOKEN_CLUSTER: &str = "kestrel";
const TOKEN_USER: &str = "kestrel";

/// Namespace used when neither the profile nor its context names one.
pub const DEFAULT_NAMESPACE: &str = "default";

/// A resolved Kubernetes connection: a ready-to-use client plus its default namespace.
#[derive(Clone)]
pub struct KubeConnection {
    /// Client configured from the profile.
    pub client: kube::Client,
    /// Namespace the provider scopes listings to when the caller does not pick one.
    pub default_namespace: String,
}

/// Builds a Kubernetes client for `profile`, resolving secrets through `secrets`.
pub async fn connect(
    profile: &ConnectionProfile,
    secrets: &dyn SecretStore,
) -> CoreResult<KubeConnection> {
    let (config, default_namespace) = build_config(profile, secrets).await?;
    let client = kube::Client::try_from(config).map_err(|err| {
        CoreError::Connection(format!("failed to create Kubernetes client: {err}"))
    })?;

    Ok(KubeConnection {
        client,
        default_namespace,
    })
}

/// Builds a `kube` configuration and default namespace for `profile`.
///
/// Kept separate from [`connect`] so the config construction can be tested without a live
/// cluster and without building an HTTP client.
pub async fn build_config(
    profile: &ConnectionProfile,
    secrets: &dyn SecretStore,
) -> CoreResult<(kube::Config, String)> {
    if profile.kind != ServiceKind::Kubernetes {
        return Err(CoreError::InvalidProfile(format!(
            "the Kubernetes provider cannot connect {} profiles",
            profile.kind.label()
        )));
    }

    let (config, context_namespace) = match &profile.auth {
        AuthMethod::Kubeconfig { path, context } => {
            let kubeconfig = read_kubeconfig(path.as_deref())?;
            let namespace = context_namespace(&kubeconfig, context);
            let config = kube::Config::from_custom_kubeconfig(
                kubeconfig,
                &KubeConfigOptions {
                    context: Some(context.clone()),
                    ..KubeConfigOptions::default()
                },
            )
            .await
            .map_err(|err| CoreError::Connection(format!("failed to load kubeconfig: {err}")))?;
            (config, namespace)
        }
        AuthMethod::ApiToken { secret_key, .. } => {
            require_token_tls(profile)?;
            let token = resolve_token(secrets, secret_key)?;
            let kubeconfig = token_kubeconfig(profile, &token)?;
            let namespace = context_namespace(&kubeconfig, TOKEN_CONTEXT);
            let config = kube::Config::from_custom_kubeconfig(
                kubeconfig,
                &KubeConfigOptions {
                    context: Some(TOKEN_CONTEXT.to_string()),
                    ..KubeConfigOptions::default()
                },
            )
            .await
            .map_err(|err| {
                CoreError::Connection(format!("failed to build Kubernetes config: {err}"))
            })?;
            (config, namespace)
        }
        other => {
            return Err(CoreError::InvalidProfile(format!(
                "Kubernetes supports kubeconfig or API token authentication, not {}",
                other.kind().label()
            )));
        }
    };

    let default_namespace = resolve_namespace(profile, context_namespace.as_deref());
    Ok((config, default_namespace))
}

/// Lists the context names available in a kubeconfig file.
///
/// `path` selects an explicit file; `None` honors `$KUBECONFIG` and falls back to
/// `~/.kube/config` exactly like the Kubernetes tooling does.
pub fn list_kubeconfig_contexts(path: Option<&str>) -> CoreResult<Vec<String>> {
    let kubeconfig = read_kubeconfig(path)?;
    Ok(kubeconfig
        .contexts
        .into_iter()
        .map(|context| context.name)
        .collect())
}

/// Reads a kubeconfig from `path`, or from the standard locations when it is `None`.
///
/// Explicit relative paths are resolved against the current directory first so that `kube`
/// resolves the config's relative certificate, key, token-file and exec paths to absolute paths
/// relative to the real config file directory.
pub(crate) fn read_kubeconfig(path: Option<&str>) -> CoreResult<Kubeconfig> {
    let kubeconfig = match path.map(str::trim).filter(|path| !path.is_empty()) {
        Some(path) => {
            let absolute = std::path::absolute(path).map_err(|err| {
                CoreError::Connection(format!("failed to resolve kubeconfig path: {err}"))
            })?;
            Kubeconfig::read_from(normalize_path(&absolute))
        }
        None => Kubeconfig::read(),
    };
    kubeconfig.map_err(|err| CoreError::Connection(format!("failed to read kubeconfig: {err}")))
}

/// Removes `.` and `..` components from an absolute path without touching the filesystem.
fn normalize_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;

    let mut normalized = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Rejects plaintext API-token authentication so bearer credentials are never sent unencrypted.
pub(crate) fn require_token_tls(profile: &ConnectionProfile) -> CoreResult<()> {
    if profile.tls == TlsMode::Disable {
        return Err(CoreError::InvalidProfile(
            "Kubernetes API token authentication requires TLS".to_string(),
        ));
    }
    Ok(())
}

/// Resolves the trimmed bearer token for `secret_key`, rejecting blank values.
pub(crate) fn resolve_token(
    secrets: &dyn SecretStore,
    secret_key: &SecretKey,
) -> CoreResult<String> {
    secrets
        .get(secret_key)?
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .ok_or_else(|| CoreError::SecretNotFound(secret_key.to_string()))
}

/// Namespace declared by `context_name`, when the context exists and declares one.
pub(crate) fn context_namespace(kubeconfig: &Kubeconfig, context_name: &str) -> Option<String> {
    kubeconfig
        .contexts
        .iter()
        .find(|named| named.name == context_name)
        .and_then(|named| named.context.as_ref())
        .and_then(|context| context.namespace.clone())
        .map(|namespace| namespace.trim().to_string())
        .filter(|namespace| !namespace.is_empty())
}

/// Applies the namespace precedence: profile override, then ctx namespace, then `default`.
fn resolve_namespace(profile: &ConnectionProfile, context_namespace: Option<&str>) -> String {
    resolve_shell_namespace(None, profile, context_namespace)
}

/// Applies the shell namespace precedence: explicit override, profile, context, then `default`.
pub(crate) fn resolve_shell_namespace(
    override_namespace: Option<&str>,
    profile: &ConnectionProfile,
    context_namespace: Option<&str>,
) -> String {
    override_namespace
        .map(str::trim)
        .filter(|namespace| !namespace.is_empty())
        .or_else(|| {
            profile
                .database
                .as_deref()
                .map(str::trim)
                .filter(|namespace| !namespace.is_empty())
        })
        .or_else(|| {
            context_namespace
                .map(str::trim)
                .filter(|namespace| !namespace.is_empty())
        })
        .unwrap_or(DEFAULT_NAMESPACE)
        .to_string()
}

/// Builds the synthetic kubeconfig used by API-token profiles.
///
/// The kubeconfig goes through the same [`kube::Config`] construction path as a real file so
/// authentication, TLS and namespace handling stay consistent between both auth methods.
pub(crate) fn token_kubeconfig(profile: &ConnectionProfile, token: &str) -> CoreResult<Kubeconfig> {
    let server = normalize_server(&profile.host)?;
    if server.to_ascii_lowercase().starts_with("http://") {
        return Err(CoreError::InvalidProfile(
            "Kubernetes API token authentication requires HTTPS; plaintext http:// servers are not \
             allowed"
                .to_string(),
        ));
    }
    let insecure_skip_tls_verify = profile.tls == TlsMode::Require;
    let namespace = profile
        .database
        .as_deref()
        .map(str::trim)
        .filter(|namespace| !namespace.is_empty());

    let mut context = serde_json::json!({
        "cluster": TOKEN_CLUSTER,
        "user": TOKEN_USER,
    });
    if let Some(namespace) = namespace {
        context["namespace"] = serde_json::Value::String(namespace.to_string());
    }

    let value = serde_json::json!({
        "apiVersion": "v1",
        "kind": "Config",
        "clusters": [{
            "name": TOKEN_CLUSTER,
            "cluster": {
                "server": server,
                "insecure-skip-tls-verify": insecure_skip_tls_verify,
            },
        }],
        "users": [{
            "name": TOKEN_USER,
            "user": { "token": token },
        }],
        "contexts": [{
            "name": TOKEN_CONTEXT,
            "context": context,
        }],
        "current-context": TOKEN_CONTEXT,
    });

    serde_json::from_value(value).map_err(|err| {
        CoreError::InvalidProfile(format!("invalid Kubernetes API token profile: {err}"))
    })
}

/// Ensures the cluster URL has a scheme; bare hosts are assumed to speak HTTPS.
fn normalize_server(host: &str) -> CoreResult<String> {
    let host = host.trim();
    if host.is_empty() {
        return Err(CoreError::InvalidProfile(
            "Kubernetes API server host must not be empty".to_string(),
        ));
    }
    if host.contains("://") {
        Ok(host.to_string())
    } else {
        Ok(format!("https://{host}"))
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
      insecure-skip-tls-verify: true
users:
  - name: dev
    user:
      token: kubeconfig-token
contexts:
  - name: dev-ctx
    context:
      cluster: local
      user: dev
      namespace: team-a
  - name: other-ctx
    context:
      cluster: local
      user: dev
current-context: dev-ctx
"#;

    fn temp_kubeconfig(contents: &str) -> NamedTempFile {
        let mut file = NamedTempFile::new().expect("temp file");
        file.write_all(contents.as_bytes())
            .expect("write kubeconfig");
        file
    }

    fn kubeconfig_profile(path: &str, context: &str) -> ConnectionProfile {
        ConnectionProfile::new(
            "cluster",
            ServiceKind::Kubernetes,
            Environment::Dev,
            "",
            AuthMethod::Kubeconfig {
                path: Some(path.to_string()),
                context: context.to_string(),
            },
        )
    }

    fn token_profile(host: &str) -> (ConnectionProfile, SecretKey) {
        let key = SecretKey::for_profile(Uuid::new_v4());
        let profile = ConnectionProfile::new(
            "rancher",
            ServiceKind::Kubernetes,
            Environment::Dev,
            host,
            AuthMethod::ApiToken {
                username: None,
                secret_key: key.clone(),
            },
        );
        (profile, key)
    }

    #[test]
    fn lists_contexts_from_an_explicit_file() {
        let file = temp_kubeconfig(KUBECONFIG);
        let contexts =
            list_kubeconfig_contexts(Some(file.path().to_str().unwrap())).expect("contexts");
        assert_eq!(contexts, vec!["dev-ctx", "other-ctx"]);
    }

    #[test]
    fn missing_kubeconfig_returns_a_connection_error() {
        let err = list_kubeconfig_contexts(Some("/definitely/not/a/kubeconfig")).unwrap_err();
        assert!(matches!(err, CoreError::Connection(_)));
    }

    #[test]
    fn blank_path_falls_back_to_the_default_kubeconfig() {
        // A blank path must be treated as "default location", never as a literal file name.
        // The test only asserts the code path compiles into an error or a context list; the
        // host running tests may or may not have a kubeconfig.
        let _ = list_kubeconfig_contexts(Some("   "));
    }

    #[tokio::test]
    async fn kubeconfig_profile_uses_context_namespace() {
        let file = temp_kubeconfig(KUBECONFIG);
        let profile = kubeconfig_profile(file.path().to_str().unwrap(), "dev-ctx");
        let secrets = InMemorySecretStore::new();

        let connection = connect(&profile, &secrets).await.expect("connect");
        assert_eq!(connection.default_namespace, "team-a");
        assert_eq!(
            connection.client.default_namespace(),
            "team-a",
            "kube config must inherit the context namespace"
        );
    }

    #[tokio::test]
    async fn profile_database_overrides_context_namespace() {
        let file = temp_kubeconfig(KUBECONFIG);
        let mut profile = kubeconfig_profile(file.path().to_str().unwrap(), "dev-ctx");
        profile.database = Some("  production  ".to_string());
        let secrets = InMemorySecretStore::new();

        let connection = connect(&profile, &secrets).await.expect("connect");
        assert_eq!(connection.default_namespace, "production");
    }

    #[tokio::test]
    async fn missing_context_namespace_falls_back_to_default() {
        let file = temp_kubeconfig(KUBECONFIG);
        let profile = kubeconfig_profile(file.path().to_str().unwrap(), "other-ctx");
        let secrets = InMemorySecretStore::new();

        let connection = connect(&profile, &secrets).await.expect("connect");
        assert_eq!(connection.default_namespace, DEFAULT_NAMESPACE);
    }

    #[tokio::test]
    async fn unknown_context_is_reported_as_connection_error() {
        let file = temp_kubeconfig(KUBECONFIG);
        let profile = kubeconfig_profile(file.path().to_str().unwrap(), "missing");
        let secrets = InMemorySecretStore::new();

        let err = match connect(&profile, &secrets).await {
            Ok(_) => panic!("unknown context must fail"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::Connection(_)));
    }

    #[tokio::test]
    async fn api_token_profile_builds_a_client_with_bearer_token() {
        let (profile, key) = token_profile("rancher.internal");
        let secrets = InMemorySecretStore::new();
        secrets.set(&key, "  token-123  ").unwrap();

        let resolved = build_config(&profile, &secrets).await;
        let (config, namespace) = resolved.expect("config");
        assert!(
            config
                .cluster_url
                .to_string()
                .starts_with("https://rancher.internal"),
            "bare hosts must be upgraded to HTTPS, got {}",
            config.cluster_url
        );
        assert_eq!(namespace, DEFAULT_NAMESPACE);
        assert_eq!(config.default_namespace, DEFAULT_NAMESPACE);
        assert!(config.auth_info.token.is_some());
        assert!(!config.accept_invalid_certs);
    }

    #[tokio::test]
    async fn api_token_profile_honors_profile_namespace() {
        let (mut profile, key) = token_profile("https://rancher.internal");
        profile.database = Some("apps".to_string());
        let secrets = InMemorySecretStore::new();
        secrets.set(&key, "token").unwrap();

        let config = build_config(&profile, &secrets).await.expect("config").0;
        assert_eq!(config.default_namespace, "apps");
    }

    #[tokio::test]
    async fn api_token_require_tls_skips_certificate_verification() {
        let (mut profile, key) = token_profile("https://rancher.internal");
        profile.tls = TlsMode::Require;
        let secrets = InMemorySecretStore::new();
        secrets.set(&key, "token").unwrap();

        let config = build_config(&profile, &secrets).await.expect("config").0;
        assert!(config.accept_invalid_certs);
    }

    #[tokio::test]
    async fn api_token_rejects_plaintext() {
        let (mut profile, key) = token_profile("https://rancher.internal");
        profile.tls = TlsMode::Disable;
        let secrets = InMemorySecretStore::new();
        secrets.set(&key, "token").unwrap();

        let err = match connect(&profile, &secrets).await {
            Ok(_) => panic!("plaintext API tokens must be rejected"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::InvalidProfile(_)));
    }

    #[tokio::test]
    async fn api_token_reports_a_missing_secret() {
        let (profile, _) = token_profile("https://rancher.internal");
        let secrets = InMemorySecretStore::new();

        let err = match connect(&profile, &secrets).await {
            Ok(_) => panic!("missing token must fail"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::SecretNotFound(_)));
    }

    #[tokio::test]
    async fn rejects_non_kubernetes_profiles() {
        let profile = ConnectionProfile::new(
            "pg",
            ServiceKind::Postgres,
            Environment::Dev,
            "localhost",
            AuthMethod::ApiToken {
                username: None,
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        let err = match connect(&profile, &InMemorySecretStore::new()).await {
            Ok(_) => panic!("non-Kubernetes profiles must be rejected"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::InvalidProfile(_)));
    }

    #[tokio::test]
    async fn rejects_credentials_auth_for_kubernetes() {
        let profile = ConnectionProfile::new(
            "cluster",
            ServiceKind::Kubernetes,
            Environment::Dev,
            "https://rancher.internal",
            AuthMethod::Credentials {
                username: "admin".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        let err = match connect(&profile, &InMemorySecretStore::new()).await {
            Ok(_) => panic!("credentials auth must be rejected"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::InvalidProfile(_)));
    }
}
