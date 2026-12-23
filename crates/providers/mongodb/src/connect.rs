//! Connection string construction and driver option mapping for MongoDB profiles.

use std::sync::Arc;
use std::time::Duration;

use kestrel_core::{
    AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretStore, ServiceKind, TlsMode,
    mongo_uri,
};
use mongodb::Client;
use mongodb::options::{ClientOptions, Tls, TlsOptions};

use crate::MongoDbProvider;
use crate::error;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SERVER_SELECTION_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_POOL_SIZE: u32 = 8;
const DEFAULT_MONGO_PORT: u16 = 27017;

/// Builds the effective connection URI for `profile`.
///
/// Credentials are injected before `ClientOptions::parse` runs so `mongodb+srv://` TXT records
/// (for example Atlas `authSource`) are resolved with authentication requested. Empty usernames
/// skip credential lookup and injection entirely.
pub(crate) fn resolve_uri(
    profile: &ConnectionProfile,
    secrets: &dyn SecretStore,
) -> CoreResult<String> {
    if profile.kind != ServiceKind::MongoDb {
        return Err(CoreError::InvalidProfile(format!(
            "the MongoDB provider cannot connect {} profiles",
            profile.kind.label()
        )));
    }

    let host = profile.host.trim();
    if host.is_empty() {
        return Err(CoreError::InvalidProfile(
            "host must not be empty".to_string(),
        ));
    }

    let mut uri = if mongo_uri::is_mongo_uri(host) {
        if mongo_uri::has_userinfo(host) {
            return Err(CoreError::InvalidProfile(
                "MongoDB URIs must not contain a username or password; enter credentials in the \
                 credential fields instead"
                    .to_string(),
            ));
        }
        mongo_uri::hosts(host).map_err(|message| {
            CoreError::InvalidProfile(format!("invalid MongoDB URI: {message}"))
        })?;
        lowercase_uri_scheme(host)
    } else {
        if let Some((scheme, _)) = host.split_once("://") {
            return Err(CoreError::InvalidProfile(format!(
                "unsupported URL scheme `{scheme}`; use a mongodb:// or mongodb+srv:// URI or a \
                 plain host"
            )));
        }
        if host.contains('@') {
            return Err(CoreError::InvalidProfile(
                "host must not embed credentials; use the username/password fields".to_string(),
            ));
        }
        if host.contains(['/', '?', '#']) {
            return Err(CoreError::InvalidProfile(
                "host must be a hostname or host:port; use a mongodb:// URI to include a \
                 database or options"
                    .to_string(),
            ));
        }
        let authority = plain_authority(host, profile.port.unwrap_or(DEFAULT_MONGO_PORT))?;
        format!("mongodb://{authority}")
    };

    let (username, password) = match &profile.auth {
        AuthMethod::Credentials {
            username,
            secret_key,
        } => {
            let username = username.trim();
            if username.is_empty() {
                (None, None)
            } else {
                let password = secrets
                    .get(secret_key)?
                    .ok_or_else(|| CoreError::SecretNotFound(secret_key.to_string()))?;
                (Some(username), Some(password))
            }
        }
        other => {
            return Err(CoreError::InvalidProfile(format!(
                "the MongoDB provider requires username/password authentication, got {}",
                other.kind().label()
            )));
        }
    };

    if let Some(auth_source) = profile
        .auth_source
        .as_deref()
        .map(str::trim)
        .filter(|auth_source| !auth_source.is_empty())
        && mongo_uri::query_param(&uri, "authSource").is_none()
    {
        uri = mongo_uri::append_query_param(&uri, "authSource", auth_source);
    }

    if let Some(username) = username {
        uri =
            mongo_uri::inject_userinfo(&uri, username, password.as_deref()).map_err(|message| {
                CoreError::InvalidProfile(format!("invalid MongoDB URI: {message}"))
            })?;
    }

    Ok(uri)
}

/// Normalizes the `mongodb://` / `mongodb+srv://` scheme to lowercase.
///
/// Kestrel accepts schemes case-insensitively, but the MongoDB driver expects lowercase.
fn lowercase_uri_scheme(uri: &str) -> String {
    let trimmed = uri.trim();
    let Some(position) = trimmed.find("://") else {
        return trimmed.to_string();
    };
    let (scheme, rest) = trimmed.split_at(position);
    format!("{}{}", scheme.to_ascii_lowercase(), rest)
}

/// Builds a `host:port` authority for plain-host profiles, rejecting malformed ports.
fn plain_authority(host: &str, default_port: u16) -> CoreResult<String> {
    if host.starts_with('[') {
        let Some(end) = host.find(']') else {
            return Err(CoreError::InvalidProfile(
                "invalid IPv6 host in MongoDB host".to_string(),
            ));
        };
        let after = &host[end + 1..];
        if after.is_empty() {
            return Ok(format!("{host}:{default_port}"));
        }
        let Some(port) = after.strip_prefix(':') else {
            return Err(CoreError::InvalidProfile(
                "invalid host after IPv6 literal".to_string(),
            ));
        };
        validate_port(port)?;
        return Ok(host.to_string());
    }

    match host.matches(':').count() {
        0 => Ok(format!("{host}:{default_port}")),
        1 => {
            let (name, port) = host.split_once(':').unwrap_or((host, ""));
            if name.is_empty() {
                return Err(CoreError::InvalidProfile(
                    "MongoDB host is missing a host name".to_string(),
                ));
            }
            validate_port(port)?;
            Ok(format!("{name}:{port}"))
        }
        _ => Ok(format!("[{host}]:{default_port}")),
    }
}

fn validate_port(port: &str) -> CoreResult<()> {
    match port.parse::<u16>() {
        Ok(parsed) if parsed > 0 => Ok(()),
        _ => Err(CoreError::InvalidProfile(
            "MongoDB port must be a number between 1 and 65535".to_string(),
        )),
    }
}

/// Database (or auth database) used by `{ping: 1}` during connection checks.
pub(crate) fn ping_database<'a>(
    auth_source: Option<&'a str>,
    database: Option<&'a str>,
) -> &'a str {
    auth_source
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| database.map(str::trim).filter(|value| !value.is_empty()))
        .unwrap_or("admin")
}

/// Applies Kestrel's fixed driver options and the profile TLS mode to parsed options.
pub(crate) fn apply_client_options(
    options: &mut ClientOptions,
    uri: &str,
    tls_mode: TlsMode,
) -> CoreResult<()> {
    options.app_name = Some("Kestrel".to_string());
    options.connect_timeout = Some(CONNECT_TIMEOUT);
    options.server_selection_timeout = Some(SERVER_SELECTION_TIMEOUT);
    options.max_pool_size = Some(MAX_POOL_SIZE);

    let hosts = mongo_uri::hosts(uri)
        .map_err(|message| CoreError::InvalidProfile(format!("invalid MongoDB URI: {message}")))?;
    let direct_connection = !mongo_uri::is_srv_uri(uri)
        && hosts.len() == 1
        && mongo_uri::query_param(uri, "replicaSet").is_none()
        && mongo_uri::query_param(uri, "loadBalanced").is_none()
        && mongo_uri::query_param(uri, "directConnection").is_none();
    if direct_connection {
        options.direct_connection = Some(true);
    }

    match tls_mode {
        TlsMode::Disable => {
            options.tls = Some(Tls::Disabled);
        }
        TlsMode::Prefer => {}
        TlsMode::Require | TlsMode::VerifyFull => {
            let (ca_file_path, cert_key_file_path) = match options.tls.take() {
                Some(Tls::Enabled(existing)) => {
                    (existing.ca_file_path, existing.cert_key_file_path)
                }
                _ => (None, None),
            };
            let tls_options = TlsOptions::builder()
                .allow_invalid_certificates(Some(matches!(tls_mode, TlsMode::Require)))
                .ca_file_path(ca_file_path)
                .cert_key_file_path(cert_key_file_path)
                .build();
            options.tls = Some(Tls::Enabled(tls_options));
        }
    }

    Ok(())
}

/// Connects a MongoDB client for `profile`, building options in memory before parsing.
pub(crate) async fn connect(
    profile: &ConnectionProfile,
    secrets: &dyn SecretStore,
) -> CoreResult<Arc<MongoDbProvider>> {
    let uri = resolve_uri(profile, secrets)?;
    let mut options = ClientOptions::parse(&uri).await.map_err(|error| {
        CoreError::InvalidProfile(format!(
            "invalid MongoDB connection options: {}",
            error::redact_mongo_uris(&error.to_string())
        ))
    })?;
    apply_client_options(&mut options, &uri, profile.tls)?;
    let client = Client::with_options(options).map_err(error::map_error)?;

    let auth_source = profile
        .auth_source
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let database = profile
        .database
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);

    Ok(Arc::new(MongoDbProvider::new(
        profile.id,
        profile.read_only,
        client,
        database,
        auth_source,
    )))
}

#[cfg(test)]
mod tests {
    use kestrel_core::{
        ConnectionProfile, ConnectionProvider, Environment, InMemorySecretStore, SecretKey, TlsMode,
    };
    use uuid::Uuid;

    use super::*;

    fn make_profile(host: &str) -> ConnectionProfile {
        ConnectionProfile::new(
            "mongo",
            ServiceKind::MongoDb,
            Environment::Dev,
            host,
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        )
    }

    fn store_for(profile: &ConnectionProfile, secret: &str) -> InMemorySecretStore {
        let store = InMemorySecretStore::new();
        let key = profile
            .auth
            .secret_key()
            .expect("credentials have a secret key");
        store.set(key, secret).unwrap();
        store
    }

    #[test]
    fn plain_host_uri_keeps_database_out_and_injects_credentials_and_auth_source() {
        let mut profile = make_profile("mongo.internal");
        profile.database = Some("appdb".to_string());
        profile.auth_source = Some("admin".to_string());
        let secrets = store_for(&profile, "p@ss:/word");

        let uri = resolve_uri(&profile, &secrets).expect("uri");
        assert!(uri.starts_with("mongodb://app:p%40ss%3A%2Fword@mongo.internal:27017"));
        assert!(!uri.contains("p@ss"));
        assert_eq!(mongo_uri::database(&uri), None);
        assert_eq!(
            mongo_uri::query_param(&uri, "authSource").as_deref(),
            Some("admin")
        );
        let (sanitized, user, password) = mongo_uri::split_userinfo(&uri).unwrap();
        assert_eq!(sanitized, "mongodb://mongo.internal:27017?authSource=admin");
        assert_eq!(user.as_deref(), Some("app"));
        assert_eq!(password.as_deref(), Some("p@ss:/word"));
    }

    #[test]
    fn empty_username_skips_secret_lookup_and_credentials() {
        let mut profile = make_profile("mongo.internal");
        profile.auth = AuthMethod::Credentials {
            username: "   ".to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        };
        let secrets = InMemorySecretStore::new();
        let uri = resolve_uri(&profile, &secrets).expect("no secret required");
        assert_eq!(uri, "mongodb://mongo.internal:27017");
        assert!(!mongo_uri::has_userinfo(&uri));
    }

    #[test]
    fn uri_mode_preserves_path_and_does_not_override_explicit_auth_source() {
        let mut profile = make_profile("mongodb+srv://cluster0.example.net/app?retryWrites=true");
        profile.database = Some("app".to_string());
        profile.auth_source = Some("admin".to_string());
        let secrets = store_for(&profile, "s3cret");

        let uri = resolve_uri(&profile, &secrets).expect("uri");
        assert!(uri.starts_with("mongodb+srv://app:s3cret@cluster0.example.net/app"));
        assert_eq!(mongo_uri::database(&uri).as_deref(), Some("app"));
        assert_eq!(
            mongo_uri::query_param(&uri, "authSource").as_deref(),
            Some("admin")
        );

        let mut explicit = make_profile("mongodb://h1:27017/app?authSource=custom");
        explicit.auth_source = Some("admin".to_string());
        let uri = resolve_uri(&explicit, &store_for(&explicit, "s3cret")).expect("uri");
        assert_eq!(
            mongo_uri::query_param(&uri, "authSource").as_deref(),
            Some("custom")
        );
    }

    #[test]
    fn uppercase_uri_scheme_is_lowercased_before_driver_parsing() {
        let mut profile = make_profile("MONGODB+SRV://cluster0.example.net/app?retryWrites=true");
        profile.database = Some("app".to_string());
        let secrets = store_for(&profile, "s3cret");
        let uri = resolve_uri(&profile, &secrets).expect("uri");
        assert!(
            uri.starts_with("mongodb+srv://app:s3cret@cluster0.example.net/app"),
            "{uri}"
        );

        let plain = make_profile("MONGODB://h1:27017/app");
        let uri = resolve_uri(&plain, &store_for(&plain, "s3cret")).expect("uri");
        assert!(
            uri.starts_with("mongodb://app:s3cret@h1:27017/app"),
            "{uri}"
        );
    }

    #[test]
    fn host_port_and_ipv6_forms_are_normalized() {
        let mut profile = make_profile("mongo.internal:27018");
        profile.port = Some(27017);
        let secrets = store_for(&profile, "s3cret");
        let uri = resolve_uri(&profile, &secrets).expect("uri");
        assert!(uri.ends_with("@mongo.internal:27018"), "{uri}");

        let mut bracketed = make_profile("mongo.internal");
        bracketed.host = "[::1]".to_string();
        bracketed.port = Some(27018);
        let uri = resolve_uri(&bracketed, &store_for(&bracketed, "s3cret")).expect("uri");
        assert!(uri.contains("@[::1]:27018"), "{uri}");

        let mut bare_v6 = make_profile("mongo.internal");
        bare_v6.host = "::1".to_string();
        bare_v6.port = Some(27019);
        let uri = resolve_uri(&bare_v6, &store_for(&bare_v6, "s3cret")).expect("uri");
        assert!(uri.contains("@[::1]:27019"), "{uri}");
    }

    #[test]
    fn invalid_hosts_and_missing_secrets_are_rejected_without_leaking_secrets() {
        let profile = make_profile("mongo.internal");
        let empty = InMemorySecretStore::new();
        assert!(matches!(
            resolve_uri(&profile, &empty),
            Err(CoreError::SecretNotFound(_))
        ));

        let mut bad = profile.clone();
        bad.host = "mongodb://app:top-secret@mongo.internal/app".to_string();
        let error = resolve_uri(&bad, &empty).expect_err("userinfo URI rejected");
        assert!(matches!(error, CoreError::InvalidProfile(_)));
        assert!(!error.to_string().contains("top-secret"));
        assert!(!error.to_string().contains("mongodb://"));

        for host in [
            "",
            "http://mongo.internal",
            "mongo.internal:notaport",
            "mongo.internal/db",
        ] {
            let mut invalid = profile.clone();
            invalid.host = host.to_string();
            assert!(matches!(
                resolve_uri(&invalid, &empty),
                Err(CoreError::InvalidProfile(_))
            ));
        }
    }

    #[test]
    fn ping_database_prefers_auth_source_then_database_then_admin() {
        assert_eq!(ping_database(Some("auth"), Some("app")), "auth");
        assert_eq!(ping_database(Some("  "), Some("app")), "app");
        assert_eq!(ping_database(None, Some(" app ")), "app");
        assert_eq!(ping_database(None, None), "admin");
    }

    #[tokio::test]
    async fn client_options_select_direct_connection_and_keep_profile_timeouts() {
        let mut options = ClientOptions::parse("mongodb://localhost:27017")
            .await
            .unwrap();
        apply_client_options(&mut options, "mongodb://localhost:27017", TlsMode::Prefer).unwrap();
        assert_eq!(options.direct_connection, Some(true));
        assert_eq!(options.app_name.as_deref(), Some("Kestrel"));
        assert_eq!(options.connect_timeout, Some(CONNECT_TIMEOUT));
        assert_eq!(
            options.server_selection_timeout,
            Some(SERVER_SELECTION_TIMEOUT)
        );
        assert_eq!(options.max_pool_size, Some(MAX_POOL_SIZE));
        assert_eq!(options.tls, None);

        for (uri, expected_direct) in [
            ("mongodb://h1:27017,h2:27017", None),
            ("mongodb://h1:27017/?replicaSet=rs0", None),
            ("mongodb://h1:27017/?loadBalanced=true", None),
            ("mongodb://h1:27017/?directConnection=false", Some(false)),
        ] {
            let mut options = ClientOptions::parse(uri).await.unwrap();
            apply_client_options(&mut options, uri, TlsMode::Prefer).unwrap();
            assert_eq!(options.direct_connection, expected_direct, "{uri}");
        }
    }

    #[tokio::test]
    async fn tls_modes_map_and_preserve_uri_certificate_files() {
        let uri = "mongodb://localhost:27017/?tlsCAFile=%2Fetc%2Fca.pem&tlsCertificateKeyFile=%2Fetc%2Fkey.pem";

        let mut require = ClientOptions::parse(uri).await.unwrap();
        apply_client_options(&mut require, uri, TlsMode::Require).unwrap();
        match require.tls {
            Some(Tls::Enabled(options)) => {
                assert_eq!(options.allow_invalid_certificates, Some(true));
                assert_eq!(
                    options.ca_file_path.as_deref(),
                    Some(std::path::Path::new("/etc/ca.pem"))
                );
                assert_eq!(
                    options.cert_key_file_path.as_deref(),
                    Some(std::path::Path::new("/etc/key.pem"))
                );
            }
            other => panic!("expected TLS enabled, got {other:?}"),
        }

        let mut verify = ClientOptions::parse(uri).await.unwrap();
        apply_client_options(&mut verify, uri, TlsMode::VerifyFull).unwrap();
        match verify.tls {
            Some(Tls::Enabled(options)) => {
                assert_eq!(options.allow_invalid_certificates, Some(false));
                assert_eq!(
                    options.ca_file_path.as_deref(),
                    Some(std::path::Path::new("/etc/ca.pem"))
                );
            }
            other => panic!("expected TLS enabled, got {other:?}"),
        }

        let mut disable = ClientOptions::parse("mongodb://localhost:27017/?tls=true")
            .await
            .unwrap();
        apply_client_options(
            &mut disable,
            "mongodb://localhost:27017/?tls=true",
            TlsMode::Disable,
        )
        .unwrap();
        assert!(matches!(disable.tls, Some(Tls::Disabled)));
    }

    #[tokio::test]
    async fn connect_builds_provider_offline_and_selects_ping_database() {
        let mut profile = make_profile("mongodb://127.0.0.1:1/app");
        profile.database = Some("app".to_string());
        profile.auth_source = Some("admin".to_string());
        let secrets = store_for(&profile, "s3cret");
        let provider = connect(&profile, &secrets).await.expect("offline client");
        assert_eq!(provider.id(), profile.id);
        assert_eq!(provider.kind(), ServiceKind::MongoDb);
        assert_eq!(provider.auth_source.as_deref(), Some("admin"));
        assert_eq!(provider.profile_database.as_deref(), Some("app"));
    }
}
