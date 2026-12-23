//! Isolated single-context kubeconfig builder for interactive Kubernetes terminals.

use kestrel_core::{
    AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretStore, ServiceKind, ShellContext,
};
use kube::config::{Kubeconfig, NamedContext};

use crate::config::{
    TOKEN_CONTEXT, context_namespace, read_kubeconfig, require_token_tls, resolve_shell_namespace,
    resolve_token, token_kubeconfig,
};

/// Builds a self-contained kubeconfig for `profile` with only the selected context, its cluster
/// and its user.
///
/// The returned kubeconfig is JSON (valid YAML for `kubectl`) and is not written to disk here.
/// Namespace precedence is: explicit `namespace`, `profile.database`, the context's namespace,
/// then `"default"`.
pub fn build_shell_context(
    profile: &ConnectionProfile,
    secrets: &dyn SecretStore,
    namespace: Option<&str>,
) -> CoreResult<ShellContext> {
    if profile.kind != ServiceKind::Kubernetes {
        return Err(CoreError::InvalidProfile(format!(
            "the Kubernetes provider cannot open a shell for {} profiles",
            profile.kind.label()
        )));
    }

    let (mut kubeconfig, context_name, warnings) = match &profile.auth {
        AuthMethod::Kubeconfig { path, context } => {
            let context_name = context.trim().to_string();
            if context_name.is_empty() {
                return Err(CoreError::InvalidProfile(
                    "kubeconfig context must not be empty".to_string(),
                ));
            }
            let kubeconfig = read_kubeconfig(path.as_deref())?;
            let (filtered, warnings) = filter_single_context(kubeconfig, &context_name)?;
            (filtered, context_name, warnings)
        }
        AuthMethod::ApiToken { secret_key, .. } => {
            require_token_tls(profile)?;
            let token = resolve_token(secrets, secret_key)?;
            let kubeconfig = token_kubeconfig(profile, &token)?;
            (kubeconfig, TOKEN_CONTEXT.to_string(), Vec::new())
        }
        other => {
            return Err(CoreError::InvalidProfile(format!(
                "Kubernetes supports kubeconfig or API token authentication, not {}",
                other.kind().label()
            )));
        }
    };

    let context_namespace = context_namespace(&kubeconfig, &context_name);
    let selected_namespace =
        resolve_shell_namespace(namespace, profile, context_namespace.as_deref());

    let selected = kubeconfig
        .contexts
        .iter_mut()
        .find(|named| named.name == context_name)
        .ok_or_else(|| {
            CoreError::Connection(format!("kubeconfig context '{context_name}' was not found"))
        })?;
    let context_body = selected.context.as_mut().ok_or_else(|| {
        CoreError::Connection(format!(
            "kubeconfig context '{context_name}' has no context data"
        ))
    })?;
    context_body.namespace = Some(selected_namespace.clone());

    kubeconfig.api_version = Some("v1".to_string());
    kubeconfig.kind = Some("Config".to_string());
    kubeconfig.current_context = Some(context_name.clone());

    let kubeconfig = serde_json::to_string_pretty(&kubeconfig)?;
    Ok(ShellContext {
        kubeconfig,
        context: context_name,
        namespace: selected_namespace,
        warnings,
    })
}

/// Keeps only the selected context plus the cluster and user it references.
fn filter_single_context(
    kubeconfig: Kubeconfig,
    context_name: &str,
) -> CoreResult<(Kubeconfig, Vec<String>)> {
    let selected_context = kubeconfig
        .contexts
        .iter()
        .find(|named| named.name == context_name)
        .cloned()
        .ok_or_else(|| {
            CoreError::Connection(format!("kubeconfig context '{context_name}' was not found"))
        })?;
    let context = selected_context.context.as_ref().ok_or_else(|| {
        CoreError::Connection(format!(
            "kubeconfig context '{context_name}' has no context data"
        ))
    })?;

    let cluster_name = context.cluster.trim();
    if cluster_name.is_empty() {
        return Err(CoreError::Connection(format!(
            "kubeconfig context '{context_name}' does not reference a cluster"
        )));
    }
    let selected_cluster = kubeconfig
        .clusters
        .iter()
        .find(|named| named.name == cluster_name)
        .cloned()
        .ok_or_else(|| {
            CoreError::Connection(format!(
                "kubeconfig context '{context_name}' references cluster '{cluster_name}', which \
                 is not defined"
            ))
        })?;
    if selected_cluster.cluster.is_none() {
        return Err(CoreError::Connection(format!(
            "kubeconfig cluster '{cluster_name}' has no cluster data"
        )));
    }

    let mut warnings = Vec::new();
    let mut auth_infos = Vec::new();
    if let Some(user_name) = context
        .user
        .as_deref()
        .map(str::trim)
        .filter(|user| !user.is_empty())
    {
        let selected_user = kubeconfig
            .auth_infos
            .iter()
            .find(|named| named.name == user_name)
            .cloned()
            .ok_or_else(|| {
                CoreError::Connection(format!(
                    "kubeconfig context '{context_name}' references user '{user_name}', which is \
                     not defined"
                ))
            })?;
        let auth_info = selected_user.auth_info.as_ref().ok_or_else(|| {
            CoreError::Connection(format!("kubeconfig user '{user_name}' has no user data"))
        })?;
        if let Some(provider) = &auth_info.auth_provider
            && provider.name.eq_ignore_ascii_case("oidc")
        {
            warnings.push(format!(
                "kubeconfig user '{user_name}' uses the legacy auth-provider: oidc plugin; switch \
                 to an exec credential plugin (for example kubelogin) instead"
            ));
        }
        auth_infos.push(selected_user);
    }

    let filtered = Kubeconfig {
        preferences: None,
        clusters: vec![selected_cluster],
        auth_infos,
        contexts: vec![NamedContext {
            name: context_name.to_string(),
            ..selected_context
        }],
        current_context: Some(context_name.to_string()),
        extensions: None,
        kind: Some("Config".to_string()),
        api_version: Some("v1".to_string()),
        other: Default::default(),
    };
    Ok((filtered, warnings))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use kestrel_core::{Environment, InMemorySecretStore, SecretKey, TlsMode};
    use tempfile::{NamedTempFile, TempDir};
    use uuid::Uuid;

    use super::*;

    const MULTI_KUBECONFIG: &str = r#"
apiVersion: v1
kind: Config
clusters:
  - name: local
    cluster:
      server: https://127.0.0.1:6443
      certificate-authority: certs/ca.crt
      insecure-skip-tls-verify: false
  - name: other
    cluster:
      server: https://127.0.0.2:6443
users:
  - name: dev
    user:
      client-certificate: certs/dev.crt
      client-key: certs/dev.key
  - name: other-user
    user:
      token: other-token
contexts:
  - name: dev-ctx
    context:
      cluster: local
      user: dev
      namespace: team-a
  - name: other-ctx
    context:
      cluster: other
      user: other-user
current-context: dev-ctx
"#;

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

    fn write_kubeconfig(dir: &TempDir, contents: &str) -> std::path::PathBuf {
        let path = dir.path().join("config");
        let mut file = fs::File::create(&path).expect("create kubeconfig");
        file.write_all(contents.as_bytes())
            .expect("write kubeconfig");
        path
    }

    #[test]
    fn filters_to_single_context_cluster_and_user() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_kubeconfig(&dir, MULTI_KUBECONFIG);
        let original = fs::read(&path).expect("read original");
        let profile = kubeconfig_profile(path.to_str().unwrap(), "other-ctx");
        let secrets = InMemorySecretStore::new();

        let context = build_shell_context(&profile, &secrets, None).expect("shell context");

        assert_eq!(context.context, "other-ctx");
        let value: serde_json::Value = serde_json::from_str(&context.kubeconfig).expect("json");
        assert_eq!(value["apiVersion"], "v1");
        assert_eq!(value["kind"], "Config");
        assert_eq!(value["current-context"], "other-ctx");

        let clusters = value["clusters"].as_array().expect("clusters");
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0]["name"], "other");

        let users = value["users"].as_array().expect("users");
        assert_eq!(users.len(), 1);
        assert_eq!(users[0]["name"], "other-user");
        assert_eq!(users[0]["user"]["token"], "other-token");

        let contexts = value["contexts"].as_array().expect("contexts");
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0]["name"], "other-ctx");
        assert_eq!(contexts[0]["context"]["cluster"], "other");
        assert_eq!(contexts[0]["context"]["user"], "other-user");

        assert_eq!(
            fs::read(&path).expect("read original again"),
            original,
            "the original kubeconfig file must not be modified"
        );
    }

    #[test]
    fn resolves_relative_certificate_and_key_paths_to_absolute() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_kubeconfig(&dir, MULTI_KUBECONFIG);
        let profile = kubeconfig_profile(path.to_str().unwrap(), "dev-ctx");
        let secrets = InMemorySecretStore::new();

        let context = build_shell_context(&profile, &secrets, None).expect("shell context");
        let value: serde_json::Value = serde_json::from_str(&context.kubeconfig).expect("json");

        let ca = value["clusters"][0]["cluster"]["certificate-authority"]
            .as_str()
            .expect("certificate-authority");
        let cert = value["users"][0]["user"]["client-certificate"]
            .as_str()
            .expect("client-certificate");
        let key = value["users"][0]["user"]["client-key"]
            .as_str()
            .expect("client-key");

        assert_eq!(ca, dir.path().join("certs/ca.crt").to_str().unwrap());
        assert_eq!(cert, dir.path().join("certs/dev.crt").to_str().unwrap());
        assert_eq!(key, dir.path().join("certs/dev.key").to_str().unwrap());
        assert!(
            std::path::Path::new(ca).is_absolute(),
            "CA path must be absolute: {ca}"
        );
        assert!(std::path::Path::new(cert).is_absolute());
        assert!(std::path::Path::new(key).is_absolute());
    }

    fn relative_path(from: &std::path::Path, to: &std::path::Path) -> std::path::PathBuf {
        let from_components: Vec<_> = from.components().collect();
        let to_components: Vec<_> = to.components().collect();
        let common = from_components
            .iter()
            .zip(&to_components)
            .take_while(|(a, b)| a == b)
            .count();
        let mut relative = std::path::PathBuf::new();
        for _ in common..from_components.len() {
            relative.push("..");
        }
        for component in &to_components[common..] {
            relative.push(component.as_os_str());
        }
        relative
    }

    #[test]
    fn resolves_relative_kubeconfig_path_against_current_dir() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_kubeconfig(&dir, MULTI_KUBECONFIG);
        let cwd = std::env::current_dir().expect("cwd");
        let relative = relative_path(&cwd, &path);
        assert!(relative.is_relative());
        let profile = kubeconfig_profile(relative.to_str().unwrap(), "dev-ctx");
        let secrets = InMemorySecretStore::new();
        let context = build_shell_context(&profile, &secrets, None).expect("shell context");
        let value: serde_json::Value = serde_json::from_str(&context.kubeconfig).expect("json");
        let ca = value["clusters"][0]["cluster"]["certificate-authority"]
            .as_str()
            .expect("certificate-authority");
        assert!(std::path::Path::new(ca).is_absolute(), "{ca}");
        assert_eq!(ca, dir.path().join("certs/ca.crt").to_str().unwrap());
    }

    #[test]
    fn warns_on_legacy_oidc_auth_provider() {
        let mut file = NamedTempFile::new().expect("temp file");
        let contents = r#"
apiVersion: v1
kind: Config
clusters:
  - name: local
    cluster:
      server: https://127.0.0.1:6443
users:
  - name: oidc-user
    user:
      auth-provider:
        name: oidc
contexts:
  - name: ctx
    context:
      cluster: local
      user: oidc-user
current-context: ctx
"#;
        file.write_all(contents.as_bytes()).expect("write");
        let profile = kubeconfig_profile(file.path().to_str().unwrap(), "ctx");
        let context =
            build_shell_context(&profile, &InMemorySecretStore::new(), None).expect("context");
        assert!(
            context
                .warnings
                .iter()
                .any(|warning| warning.contains("exec")),
            "expected exec plugin warning, got {:?}",
            context.warnings
        );
    }

    #[test]
    fn missing_context_cluster_or_user_is_reported() {
        let secrets = InMemorySecretStore::new();
        let dir = TempDir::new().expect("tempdir");
        let path = write_kubeconfig(&dir, MULTI_KUBECONFIG);

        let missing_context = build_shell_context(
            &kubeconfig_profile(path.to_str().unwrap(), "ghost"),
            &secrets,
            None,
        )
        .expect_err("missing context must fail");
        assert!(matches!(missing_context, CoreError::Connection(_)));
        assert!(missing_context.to_string().contains("ghost"));

        let broken = r#"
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
  - name: no-cluster
    context:
      cluster: missing-cluster
      user: dev
  - name: no-user
    context:
      cluster: local
      user: missing-user
"#;
        let path = write_kubeconfig(&dir, broken);
        let no_cluster = build_shell_context(
            &kubeconfig_profile(path.to_str().unwrap(), "no-cluster"),
            &secrets,
            None,
        )
        .expect_err("missing cluster must fail");
        assert!(no_cluster.to_string().contains("missing-cluster"));

        let no_user = build_shell_context(
            &kubeconfig_profile(path.to_str().unwrap(), "no-user"),
            &secrets,
            None,
        )
        .expect_err("missing user must fail");
        assert!(no_user.to_string().contains("missing-user"));
    }

    #[test]
    fn api_token_rejects_http_and_tls_disable_and_redacts_debug() {
        let secrets = InMemorySecretStore::new();

        let (profile, key) = token_profile("http://rancher.internal");
        secrets.set(&key, "super-secret-token").unwrap();
        let err = build_shell_context(&profile, &secrets, None).expect_err("http must be rejected");
        assert!(matches!(err, CoreError::InvalidProfile(_)));
        assert!(!err.to_string().contains("super-secret-token"));

        let (mut profile, key) = token_profile("https://rancher.internal");
        profile.tls = TlsMode::Disable;
        secrets.set(&key, "super-secret-token").unwrap();
        let err = build_shell_context(&profile, &secrets, None).expect_err("TLS disable must fail");
        assert!(matches!(err, CoreError::InvalidProfile(_)));

        let (mut profile, key) = token_profile("rancher.internal");
        profile.tls = TlsMode::VerifyFull;
        secrets.set(&key, "super-secret-token").unwrap();
        let context = build_shell_context(&profile, &secrets, None).expect("shell context");
        let debug = format!("{context:?}");
        assert!(debug.contains("kubeconfig: \"<redacted>\""));
        assert!(!debug.contains("super-secret-token"));
        assert!(context.kubeconfig.contains("super-secret-token"));
    }

    #[test]
    fn namespace_precedence_is_override_profile_context_default() {
        let dir = TempDir::new().expect("tempdir");
        let without_ns = r#"
apiVersion: v1
kind: Config
clusters:
  - name: local
    cluster:
      server: https://127.0.0.1:6443
users:
  - name: dev
    user:
      token: kubeconfig-token
contexts:
  - name: no-ns
    context:
      cluster: local
      user: dev
"#;
        let path = write_kubeconfig(&dir, without_ns);
        let secrets = InMemorySecretStore::new();
        let mut profile = kubeconfig_profile(path.to_str().unwrap(), "no-ns");

        let default_ctx = build_shell_context(&profile, &secrets, None).expect("default namespace");
        assert_eq!(default_ctx.namespace, "default");
        let value: serde_json::Value = serde_json::from_str(&default_ctx.kubeconfig).expect("json");
        assert_eq!(value["contexts"][0]["context"]["namespace"], "default");

        profile.database = Some("  production  ".to_string());
        let profile_ctx = build_shell_context(&profile, &secrets, None).expect("profile namespace");
        assert_eq!(profile_ctx.namespace, "production");
        let value: serde_json::Value = serde_json::from_str(&profile_ctx.kubeconfig).expect("json");
        assert_eq!(value["contexts"][0]["context"]["namespace"], "production");

        let override_ctx =
            build_shell_context(&profile, &secrets, Some("  clicked  ")).expect("override");
        assert_eq!(override_ctx.namespace, "clicked");
        let value: serde_json::Value =
            serde_json::from_str(&override_ctx.kubeconfig).expect("json");
        assert_eq!(value["contexts"][0]["context"]["namespace"], "clicked");

        // Context namespace beats "default" but loses to profile.database.
        let with_ctx_ns = MULTI_KUBECONFIG;
        let path = write_kubeconfig(&dir, with_ctx_ns);
        let mut profile = kubeconfig_profile(path.to_str().unwrap(), "dev-ctx");
        let ctx_ctx = build_shell_context(&profile, &secrets, None).expect("context namespace");
        assert_eq!(ctx_ctx.namespace, "team-a");

        profile.database = Some("from-profile".to_string());
        let profile_ctx = build_shell_context(&profile, &secrets, None).expect("profile wins");
        assert_eq!(profile_ctx.namespace, "from-profile");

        let override_ctx =
            build_shell_context(&profile, &secrets, Some("from-click")).expect("override wins");
        assert_eq!(override_ctx.namespace, "from-click");
    }

    #[test]
    fn factory_shell_context_uses_builder() {
        use kestrel_core::ProviderFactory;

        let dir = TempDir::new().expect("tempdir");
        let path = write_kubeconfig(&dir, MULTI_KUBECONFIG);
        let profile = kubeconfig_profile(path.to_str().unwrap(), "dev-ctx");
        let context = crate::KubeProviderFactory
            .shell_context(&profile, &InMemorySecretStore::new(), Some("team-b"))
            .expect("factory shell context");
        assert_eq!(context.context, "dev-ctx");
        assert_eq!(context.namespace, "team-b");
    }
}
