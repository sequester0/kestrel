//! Endpoint, region and credential resolution for MinIO profiles.

use kestrel_core::{AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretStore};
use kestrel_provider_http::HttpTarget;

/// Region used when the profile does not carry a `region:` tag.
pub const DEFAULT_REGION: &str = "us-east-1";

/// Prefix of the profile tag that overrides [`DEFAULT_REGION`].
pub const REGION_TAG_PREFIX: &str = "region:";

/// Fully resolved connection settings for a MinIO endpoint.
///
/// The secret is kept in memory only; `Debug` is intentionally not derived so credentials can
/// never end up in a log line through a stray `{:?}`.
#[derive(Clone)]
pub struct MinioConfig {
    endpoint: String,
    region: String,
    access_key: String,
    secret_key: String,
}

impl MinioConfig {
    /// Creates a config from already resolved parts.
    ///
    /// The endpoint is normalized (scheme added, trailing slashes stripped) when the provider is
    /// built, so callers may pass `localhost:9000` or `https://s3.example.com/`.
    pub fn new(
        endpoint: impl Into<String>,
        region: impl Into<String>,
        access_key: impl Into<String>,
        secret_key: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            region: region.into(),
            access_key: access_key.into(),
            secret_key: secret_key.into(),
        }
    }

    /// Resolves the endpoint, region and credentials of `profile`.
    ///
    /// MinIO only accepts username/password credentials. The username becomes the S3 access key
    /// and the stored secret becomes the S3 secret key.
    pub fn from_profile(
        profile: &ConnectionProfile,
        secrets: &dyn SecretStore,
    ) -> CoreResult<Self> {
        if !matches!(profile.auth, AuthMethod::Credentials { .. }) {
            return Err(CoreError::InvalidProfile(
                "MinIO requires username and secret key credentials".to_string(),
            ));
        }

        let target = HttpTarget::from_profile(profile, secrets)?;
        let auth = target.auth.ok_or_else(|| {
            CoreError::InvalidProfile(
                "MinIO requires username and secret key credentials".to_string(),
            )
        })?;

        Ok(Self {
            endpoint: target.base_url,
            region: region_from_tags(&profile.tags),
            access_key: auth.username,
            secret_key: auth.password,
        })
    }

    /// Raw endpoint as configured by the profile or caller.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// S3 region name used for signing.
    pub fn region(&self) -> &str {
        &self.region
    }

    /// S3 access key (the profile username).
    pub(crate) fn access_key(&self) -> &str {
        &self.access_key
    }

    /// S3 secret key resolved from the secret store.
    pub(crate) fn secret_key(&self) -> &str {
        &self.secret_key
    }
}

impl std::fmt::Debug for MinioConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MinioConfig")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("access_key", &self.access_key)
            .field("secret_key", &"<redacted>")
            .finish()
    }
}

/// Picks the region from the first `region:<name>` tag, falling back to [`DEFAULT_REGION`].
pub fn region_from_tags(tags: &[String]) -> String {
    tags.iter()
        .find_map(|tag| tag.trim().strip_prefix(REGION_TAG_PREFIX))
        .map(str::trim)
        .filter(|region| !region.is_empty())
        .unwrap_or(DEFAULT_REGION)
        .to_string()
}

/// Normalizes an endpoint into `scheme://host[:port][/base]`, adding `http://` when the caller
/// omitted the scheme, stripping the scheme's default port and trailing slashes so URL joins and
/// request signing stay predictable.
pub(crate) fn normalize_endpoint(raw: &str) -> CoreResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidProfile(
            "endpoint must not be empty".to_string(),
        ));
    }

    let (scheme, remainder) = match trimmed.split_once("://") {
        Some((scheme, remainder)) => {
            if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
                return Err(CoreError::InvalidProfile(format!(
                    "unsupported endpoint scheme `{scheme}`; use http:// or https://"
                )));
            }
            (scheme.to_ascii_lowercase(), remainder)
        }
        None => ("http".to_string(), trimmed),
    };

    let (authority, path) = match remainder.split_once('/') {
        Some((authority, path)) => (authority, path.trim_end_matches('/')),
        None => (remainder, ""),
    };
    if authority.is_empty() {
        return Err(CoreError::InvalidProfile(
            "endpoint must include a host name".to_string(),
        ));
    }

    let default_port = match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    let authority = strip_default_port(authority, default_port);
    let path = if path.is_empty() {
        String::new()
    } else {
        format!("/{path}")
    };
    Ok(format!("{scheme}://{authority}{path}"))
}

/// Removes `:port` from `authority` when it equals `default_port`, preserving IPv6 brackets.
fn strip_default_port(authority: &str, default_port: Option<u16>) -> String {
    let Some(default_port) = default_port else {
        return authority.to_string();
    };

    if let Some(rest) = authority.strip_prefix('[') {
        let Some(closing) = rest.find(']') else {
            return authority.to_string();
        };
        let suffix = &rest[closing + 1..];
        let is_default = suffix
            .strip_prefix(':')
            .and_then(|port| port.parse::<u16>().ok())
            == Some(default_port);
        return if is_default {
            authority[..closing + 2].to_string()
        } else {
            authority.to_string()
        };
    }

    match authority.rsplit_once(':') {
        Some((host, port))
            if !host.contains(':') && port.parse::<u16>().ok() == Some(default_port) =>
        {
            host.to_string()
        }
        _ => authority.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{Environment, InMemorySecretStore, SecretKey, ServiceKind};
    use uuid::Uuid;

    fn credentials_profile(tags: &[&str]) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "minio",
            ServiceKind::Minio,
            Environment::Dev,
            "minio.internal:9000",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.tags = tags.iter().map(|tag| tag.to_string()).collect();
        profile
    }

    fn store_for(profile: &ConnectionProfile, secret: &str) -> InMemorySecretStore {
        let store = InMemorySecretStore::new();
        let key = profile
            .auth
            .secret_key()
            .expect("profile must reference a stored secret");
        store.set(key, secret).unwrap();
        store
    }

    #[test]
    fn region_defaults_to_us_east_1() {
        assert_eq!(region_from_tags(&[]), "us-east-1");
        assert_eq!(
            region_from_tags(&["prod".to_string(), "eu".to_string()]),
            "us-east-1"
        );
        assert_eq!(region_from_tags(&["region:".to_string()]), "us-east-1");
        assert_eq!(region_from_tags(&[" region:   ".to_string()]), "us-east-1");
    }

    #[test]
    fn region_tag_overrides_the_default() {
        assert_eq!(
            region_from_tags(&["prod".to_string(), "region:eu-central-1".to_string()]),
            "eu-central-1"
        );
        assert_eq!(
            region_from_tags(&["region: ap-south-1 ".to_string()]),
            "ap-south-1"
        );
        // The first non-empty region tag wins.
        assert_eq!(
            region_from_tags(&[
                "region:eu-west-1".to_string(),
                "region:us-west-2".to_string()
            ]),
            "eu-west-1"
        );
    }

    #[test]
    fn endpoint_normalization_adds_http_and_strips_slashes() {
        assert_eq!(
            normalize_endpoint("minio.internal:9000/").unwrap(),
            "http://minio.internal:9000"
        );
        assert_eq!(
            normalize_endpoint("  http://minio.internal:9000///  ").unwrap(),
            "http://minio.internal:9000"
        );
        assert_eq!(
            normalize_endpoint("HTTPS://s3.example.com/base/").unwrap(),
            "https://s3.example.com/base"
        );
        assert_eq!(
            normalize_endpoint("https://s3.example.com").unwrap(),
            "https://s3.example.com"
        );
    }

    #[test]
    fn endpoint_normalization_strips_default_scheme_ports() {
        assert_eq!(
            normalize_endpoint("https://s3api.example.com:443").unwrap(),
            "https://s3api.example.com"
        );
        assert_eq!(
            normalize_endpoint("https://s3api.example.com:443/base/").unwrap(),
            "https://s3api.example.com/base"
        );
        assert_eq!(
            normalize_endpoint("http://example.com:80").unwrap(),
            "http://example.com"
        );
        assert_eq!(
            normalize_endpoint("https://[::1]:443/base").unwrap(),
            "https://[::1]/base"
        );
        assert_eq!(
            normalize_endpoint("http://[2001:db8::1]:80").unwrap(),
            "http://[2001:db8::1]"
        );
    }

    #[test]
    fn endpoint_normalization_preserves_non_default_ports() {
        assert_eq!(
            normalize_endpoint("https://s3api.example.com:9000").unwrap(),
            "https://s3api.example.com:9000"
        );
        assert_eq!(
            normalize_endpoint("http://example.com:443").unwrap(),
            "http://example.com:443"
        );
        assert_eq!(
            normalize_endpoint("https://s3api.example.com:80").unwrap(),
            "https://s3api.example.com:80"
        );
        assert_eq!(
            normalize_endpoint("http://example.com:8080/base").unwrap(),
            "http://example.com:8080/base"
        );
        assert_eq!(
            normalize_endpoint("https://[::1]:9000").unwrap(),
            "https://[::1]:9000"
        );
    }

    #[test]
    fn endpoint_normalization_rejects_invalid_input() {
        assert!(matches!(
            normalize_endpoint("   "),
            Err(CoreError::InvalidProfile(_))
        ));
        assert!(matches!(
            normalize_endpoint("ftp://minio.internal"),
            Err(CoreError::InvalidProfile(_))
        ));
        assert!(matches!(
            normalize_endpoint("https://"),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn profile_resolution_uses_http_target_and_secret_store() {
        let profile = credentials_profile(&["region:eu-central-1"]);
        let secrets = store_for(&profile, "s3cret");
        let config = MinioConfig::from_profile(&profile, &secrets).unwrap();

        assert_eq!(config.endpoint(), "http://minio.internal:9000");
        assert_eq!(config.region(), "eu-central-1");
        assert_eq!(config.access_key(), "kestrel");
        assert_eq!(config.secret_key(), "s3cret");
    }

    #[test]
    fn profile_resolution_omits_the_default_https_port() {
        let mut profile = credentials_profile(&[]);
        profile.host = "https://s3api.example.com".to_string();
        profile.port = Some(443);
        let secrets = store_for(&profile, "s3cret");
        let config = MinioConfig::from_profile(&profile, &secrets).unwrap();

        assert_eq!(config.endpoint(), "https://s3api.example.com");
    }

    #[test]
    fn profile_resolution_defaults_the_region() {
        let profile = credentials_profile(&[]);
        let secrets = store_for(&profile, "s3cret");
        let config = MinioConfig::from_profile(&profile, &secrets).unwrap();
        assert_eq!(config.region(), DEFAULT_REGION);
    }

    #[test]
    fn profile_resolution_reports_a_missing_secret() {
        let profile = credentials_profile(&[]);
        let secrets = InMemorySecretStore::new();
        let err = MinioConfig::from_profile(&profile, &secrets).unwrap_err();
        assert!(matches!(err, CoreError::SecretNotFound(_)));
    }

    #[test]
    fn profile_resolution_rejects_non_credential_auth() {
        let mut profile = credentials_profile(&[]);
        profile.auth = AuthMethod::ApiToken {
            username: Some("ci".to_string()),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        };
        let secrets = InMemorySecretStore::new();
        let err = MinioConfig::from_profile(&profile, &secrets).unwrap_err();
        assert!(matches!(err, CoreError::InvalidProfile(_)));
    }

    #[test]
    fn debug_output_redacts_the_secret() {
        let debug = format!(
            "{:?}",
            MinioConfig::new("http://minio", "us-east-1", "key", "pw")
        );
        assert!(debug.contains("http://minio"));
        assert!(debug.contains("key"));
        assert!(!debug.contains("pw"));
        assert!(debug.contains("<redacted>"));
    }
}
