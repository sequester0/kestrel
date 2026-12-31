//! Shared HTTP plumbing for Kestrel's management-API providers.
//!
//! RabbitMQ, MinIO and Jenkins all talk to an HTTP management/REST API with optional Basic
//! authentication. Keeping the `reqwest` dependency here means every provider links exactly one
//! TLS stack (rustls with the `ring` backend) and never re-declares `reqwest` features itself:
//! provider crates use the re-exported [`reqwest`] module.
//!
//! ```ignore
//! let target = HttpTarget::from_profile(profile, secrets.as_ref())?;
//! let client = build_client()?;
//! let mut request = client.get(format!("{}/api/queues", target.base_url));
//! if let Some(auth) = &target.auth {
//!     request = auth.apply(request);
//! }
//! let response = request.header(reqwest::header::HOST, &target.host_header).send().await?;
//! ```

use std::fmt;
use std::time::Duration;

pub use reqwest;

use kestrel_core::{AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretStore};

/// Timeout applied while establishing the TCP/TLS connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Timeout applied to a complete request/response exchange.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// `User-Agent` header sent by every Kestrel provider request.
pub const USER_AGENT: &str = "kestrel/0.1.0";

/// Maximum number of response-body characters included in an error message.
const MAX_ERROR_BODY_CHARS: usize = 240;

/// HTTP Basic authentication credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpAuth {
    /// User name.
    pub username: String,
    /// Password, token or API key.
    pub password: String,
}

impl HttpAuth {
    /// Creates Basic authentication credentials.
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }

    /// Applies these credentials to `request` using HTTP Basic authentication.
    pub fn apply(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request.basic_auth(&self.username, Some(&self.password))
    }
}

impl fmt::Debug for HttpAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print the password: provider errors and logs include this type.
        f.debug_struct("HttpAuth")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Resolved endpoint of an HTTP provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpTarget {
    /// `scheme://host[:port]/base/path`, without a trailing slash or a default scheme port.
    pub base_url: String,
    /// Value for the `Host` header, including the port only when it is non-default for the scheme.
    pub host_header: String,
    /// Basic authentication credentials, when the profile uses them.
    pub auth: Option<HttpAuth>,
}

impl HttpTarget {
    /// Resolves the endpoint and credentials of `profile`.
    ///
    /// The scheme is taken from `profile.host` when it starts with `http://` or `https://` and
    /// defaults to `http://` otherwise. A port written in `profile.host` wins; otherwise
    /// `profile.port` is used, falling back to the service kind's default port. Any base path
    /// (for example Jenkins behind `/jenkins`) is preserved.
    pub fn from_profile(
        profile: &ConnectionProfile,
        secrets: &dyn SecretStore,
    ) -> CoreResult<Self> {
        let mut target = Self::endpoint(profile)?;
        target.auth = resolve_auth(profile, secrets)?;
        Ok(target)
    }

    /// Resolves only the endpoint of `profile`, following the rules of [`Self::from_profile`].
    ///
    /// For services whose credentials are optional or are not sent as Basic authentication.
    pub fn endpoint(profile: &ConnectionProfile) -> CoreResult<Self> {
        let raw = profile.host.trim();
        if raw.is_empty() {
            return Err(CoreError::InvalidProfile(
                "host must not be empty".to_string(),
            ));
        }

        let (scheme, remainder) = if raw
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        {
            ("https", &raw[8..])
        } else if raw
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        {
            ("http", &raw[7..])
        } else if raw.contains("://") {
            let scheme = raw.split_once("://").map_or("", |(scheme, _)| scheme);
            return Err(CoreError::InvalidProfile(format!(
                "unsupported URL scheme `{scheme}`; use http:// or https://"
            )));
        } else {
            ("http", raw)
        };

        let (authority, base_path) = match remainder.split_once('/') {
            Some((authority, path)) => (authority, format!("/{}", path.trim_end_matches('/'))),
            None => (remainder, String::new()),
        };
        let base_path = base_path.trim_end_matches('/').to_string();

        let (host, explicit_port) = split_host_port(authority);
        let host = host.trim();
        if host.is_empty() {
            return Err(CoreError::InvalidProfile(
                "host must include a host name".to_string(),
            ));
        }

        let port = explicit_port
            .or(profile.port)
            .or_else(|| profile.kind.default_port());

        // Default scheme ports are omitted from both the Host header and the base URL: reverse
        // proxies and HTTP clients normalize away `:443`/`:80`, while request signers would
        // otherwise include it and produce a mismatched signature.
        let authority_for_url = match port {
            Some(port) if Some(port) != default_scheme_port(scheme) => format!("{host}:{port}"),
            _ => host.to_string(),
        };
        let host_header = authority_for_url.clone();
        let base_url = format!("{scheme}://{authority_for_url}{base_path}");

        Ok(Self {
            base_url,
            host_header,
            auth: None,
        })
    }
}

fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .user_agent(USER_AGENT)
}

/// Builds the shared HTTP client used by every provider.
pub fn build_client() -> CoreResult<reqwest::Client> {
    client_builder().build().map_err(map_reqwest_error)
}

/// Builds an HTTP client that never follows redirects.
///
/// A redirect may resend a request body to another endpoint of the server. Pass `false` for
/// `verify_certificate` only when the user chose [`kestrel_core::TlsMode::Require`].
pub fn build_client_without_redirects(verify_certificate: bool) -> CoreResult<reqwest::Client> {
    client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(!verify_certificate)
        .build()
        .map_err(map_reqwest_error)
}

/// Builds an HTTP client with an in-memory cookie store.
///
/// Jenkins CSRF protection binds the crumb to the `JSESSIONID` cookie issued by the crumb issuer;
/// retrying the build request requires the client to retain and replay that cookie.
pub fn build_client_with_cookies() -> CoreResult<reqwest::Client> {
    client_builder()
        .cookie_store(true)
        .build()
        .map_err(map_reqwest_error)
}

/// Maps a transport-level `reqwest` failure to a [`CoreError`].
pub fn map_reqwest_error(err: reqwest::Error) -> CoreError {
    if err.is_timeout() {
        return CoreError::Timeout;
    }
    if err.is_builder() {
        return CoreError::Internal(format!("invalid HTTP client configuration: {err}"));
    }
    if err.is_connect() {
        return CoreError::Connection(format!("could not connect: {err}"));
    }
    if err.is_redirect() {
        return CoreError::Provider(format!("too many redirects: {err}"));
    }
    if err.is_status() {
        return CoreError::Provider(format!("unexpected response status: {err}"));
    }
    if err.is_body() || err.is_decode() {
        return CoreError::Provider(format!("invalid response body: {err}"));
    }
    if err.is_request() {
        return CoreError::Connection(format!("request failed: {err}"));
    }
    CoreError::Connection(err.to_string())
}

/// Maps a non-success HTTP status and response body to a [`CoreError`].
///
/// `401`/`403` become [`CoreError::Auth`]; every other status becomes [`CoreError::Provider`].
/// The body is collapsed to one line and truncated so huge HTML error pages cannot bloat logs.
pub fn map_status_error(status: reqwest::StatusCode, body: &str) -> CoreError {
    let snippet = body_snippet(body);
    let message = if snippet.is_empty() {
        format!("HTTP {}", status.as_u16())
    } else {
        format!("HTTP {}: {snippet}", status.as_u16())
    };

    if matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) {
        CoreError::Auth(message)
    } else {
        CoreError::Provider(message)
    }
}

/// Percent-encodes one RFC 3986 path segment.
///
/// Only unreserved characters (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`) are kept as-is; every
/// other byte of the UTF-8 encoding is written as uppercase `%XX`. In particular `/` becomes
/// `%2F` and spaces become `%20` (never `+`, which is form encoding and has no meaning in paths).
pub fn encode_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";

    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char);
            }
            other => {
                encoded.push('%');
                encoded.push(HEX[(other >> 4) as usize] as char);
                encoded.push(HEX[(other & 0x0F) as usize] as char);
            }
        }
    }
    encoded
}

/// Resolves Basic authentication credentials from the profile's auth method.
fn resolve_auth(
    profile: &ConnectionProfile,
    secrets: &dyn SecretStore,
) -> CoreResult<Option<HttpAuth>> {
    let (username, secret_key) = match &profile.auth {
        AuthMethod::Credentials {
            username,
            secret_key,
        } => (username.clone(), secret_key),
        AuthMethod::ApiToken {
            username,
            secret_key,
        } => (username.clone().unwrap_or_default(), secret_key),
        AuthMethod::Kafka { .. } | AuthMethod::WindowsAuth | AuthMethod::Kubeconfig { .. } => {
            return Ok(None);
        }
    };

    let password = secrets
        .get(secret_key)?
        .ok_or_else(|| CoreError::SecretNotFound(secret_key.to_string()))?;
    Ok(Some(HttpAuth { username, password }))
}

/// Splits `authority` into host (brackets kept for IPv6) and an optional explicit port.
fn split_host_port(authority: &str) -> (&str, Option<u16>) {
    if let Some(offset) = authority.strip_prefix('[').and_then(|rest| rest.find(']')) {
        // `offset` is relative to the text after `[`; the closing bracket is one byte later.
        let closing = offset + 1;
        let host = &authority[..=closing];
        let port = authority[closing + 1..]
            .strip_prefix(':')
            .and_then(|port| port.parse::<u16>().ok());
        return (host, port);
    }

    match authority.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            match port.parse::<u16>() {
                Ok(port) => (host, Some(port)),
                Err(_) => (authority, None),
            }
        }
        _ => (authority, None),
    }
}

/// Default port for an HTTP scheme, used to decide whether the `Host` header needs a port.
fn default_scheme_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

/// Collapses a response body to a single line and truncates it to [`MAX_ERROR_BODY_CHARS`].
fn body_snippet(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_ERROR_BODY_CHARS {
        return collapsed;
    }

    let mut snippet: String = collapsed.chars().take(MAX_ERROR_BODY_CHARS - 1).collect();
    snippet.push('…');
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{Environment, InMemorySecretStore, SecretKey, ServiceKind};
    use uuid::Uuid;

    fn credentials_profile(kind: ServiceKind, host: &str) -> ConnectionProfile {
        ConnectionProfile::new(
            "test",
            kind,
            Environment::Dev,
            host,
            AuthMethod::Credentials {
                username: "admin".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        )
    }

    fn token_profile(host: &str, username: Option<&str>) -> ConnectionProfile {
        ConnectionProfile::new(
            "ci",
            ServiceKind::Jenkins,
            Environment::Dev,
            host,
            AuthMethod::ApiToken {
                username: username.map(str::to_string),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        )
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
    fn bare_host_uses_http_and_the_service_port() {
        let profile = credentials_profile(ServiceKind::RabbitMq, "rabbit.internal");
        let secrets = store_for(&profile, "s3cret");
        let target = HttpTarget::from_profile(&profile, &secrets).unwrap();

        assert_eq!(target.base_url, "http://rabbit.internal:15672");
        assert_eq!(target.host_header, "rabbit.internal:15672");
        assert_eq!(
            target.auth,
            Some(HttpAuth::new("admin", "s3cret")),
            "credentials resolve through the secret store"
        );
    }

    #[test]
    fn https_scheme_and_base_path_are_preserved() {
        let profile =
            credentials_profile(ServiceKind::Jenkins, "https://jenkins.internal/jenkins/");
        let secrets = store_for(&profile, "pw");
        let target = HttpTarget::from_profile(&profile, &secrets).unwrap();

        assert_eq!(target.base_url, "https://jenkins.internal:8080/jenkins");
        assert_eq!(target.host_header, "jenkins.internal:8080");
    }

    #[test]
    fn custom_profile_port_is_applied() {
        let mut profile = credentials_profile(ServiceKind::Minio, "minio.internal");
        profile.port = Some(9443);
        let secrets = store_for(&profile, "pw");
        let target = HttpTarget::from_profile(&profile, &secrets).unwrap();

        assert_eq!(target.base_url, "http://minio.internal:9443");
        assert_eq!(target.host_header, "minio.internal:9443");
    }

    #[test]
    fn explicit_port_in_host_wins_over_the_profile_port() {
        let mut profile =
            credentials_profile(ServiceKind::Jenkins, "https://jenkins.internal:443/jenkins");
        profile.port = Some(8080);
        let secrets = store_for(&profile, "pw");
        let target = HttpTarget::from_profile(&profile, &secrets).unwrap();

        assert_eq!(target.base_url, "https://jenkins.internal/jenkins");
        // 443 is the default HTTPS port, so the Host header omits it.
        assert_eq!(target.host_header, "jenkins.internal");
    }

    #[test]
    fn default_scheme_port_is_omitted_from_the_base_url_and_host_header() {
        let mut profile = credentials_profile(ServiceKind::Minio, "http://minio.internal");
        profile.port = Some(80);
        let secrets = store_for(&profile, "pw");
        let target = HttpTarget::from_profile(&profile, &secrets).unwrap();

        assert_eq!(target.base_url, "http://minio.internal");
        assert_eq!(target.host_header, "minio.internal");
    }

    #[test]
    fn https_default_port_443_is_omitted_from_the_base_url() {
        let mut profile = credentials_profile(ServiceKind::Minio, "https://s3api.example.com");
        profile.port = Some(443);
        let secrets = store_for(&profile, "pw");
        let target = HttpTarget::from_profile(&profile, &secrets).unwrap();

        assert_eq!(target.base_url, "https://s3api.example.com");
        assert_eq!(target.host_header, "s3api.example.com");
    }

    #[test]
    fn non_default_scheme_ports_are_preserved() {
        let cases = [
            ("http://example.com", Some(443), "http://example.com:443"),
            ("https://example.com", Some(80), "https://example.com:80"),
            (
                "https://example.com",
                Some(9000),
                "https://example.com:9000",
            ),
            ("http://example.com", Some(8080), "http://example.com:8080"),
        ];

        for (host, port, expected) in cases {
            let mut profile = credentials_profile(ServiceKind::Minio, host);
            profile.port = port;
            let secrets = store_for(&profile, "pw");
            let target = HttpTarget::from_profile(&profile, &secrets).unwrap();
            assert_eq!(target.base_url, expected);
            assert_eq!(
                target.host_header,
                expected.split_once("://").unwrap().1,
                "host header must match the URL authority for {host}"
            );
        }
    }

    #[test]
    fn missing_port_falls_back_to_the_service_default() {
        let mut profile = credentials_profile(ServiceKind::Minio, "minio.internal");
        profile.port = None;
        let secrets = store_for(&profile, "pw");
        let target = HttpTarget::from_profile(&profile, &secrets).unwrap();

        assert_eq!(target.base_url, "http://minio.internal:9000");
        assert_eq!(target.host_header, "minio.internal:9000");
    }

    #[test]
    fn trailing_slashes_are_stripped() {
        let profile = credentials_profile(ServiceKind::Minio, "http://minio.internal/");
        let secrets = store_for(&profile, "pw");
        let target = HttpTarget::from_profile(&profile, &secrets).unwrap();

        assert_eq!(target.base_url, "http://minio.internal:9000");
    }

    #[test]
    fn ipv6_hosts_keep_their_brackets() {
        let mut profile = credentials_profile(ServiceKind::Minio, "[::1]");
        profile.port = None;
        let secrets = store_for(&profile, "pw");
        let target = HttpTarget::from_profile(&profile, &secrets).unwrap();

        assert_eq!(target.base_url, "http://[::1]:9000");
        assert_eq!(target.host_header, "[::1]:9000");
    }

    #[test]
    fn api_token_auth_uses_the_optional_username() {
        let profile = token_profile("https://jenkins.internal", Some("ci"));
        let secrets = store_for(&profile, "token");
        let target = HttpTarget::from_profile(&profile, &secrets).unwrap();
        assert_eq!(target.auth, Some(HttpAuth::new("ci", "token")));

        let anonymous = token_profile("https://jenkins.internal", None);
        let secrets = store_for(&anonymous, "token");
        let target = HttpTarget::from_profile(&anonymous, &secrets).unwrap();
        assert_eq!(target.auth, Some(HttpAuth::new("", "token")));
    }

    #[test]
    fn non_http_auth_methods_need_no_secret() {
        let profile = ConnectionProfile::new(
            "sql",
            ServiceKind::Mssql,
            Environment::Dev,
            "sql.internal",
            AuthMethod::WindowsAuth,
        );
        let secrets = InMemorySecretStore::new();
        let target = HttpTarget::from_profile(&profile, &secrets).unwrap();
        assert!(target.auth.is_none());
    }

    #[test]
    fn missing_secret_is_reported() {
        let profile = credentials_profile(ServiceKind::Minio, "minio.internal");
        let secrets = InMemorySecretStore::new();
        let err = HttpTarget::from_profile(&profile, &secrets).unwrap_err();
        assert!(matches!(err, CoreError::SecretNotFound(_)));
    }

    #[test]
    fn invalid_hosts_are_rejected() {
        let secrets = InMemorySecretStore::new();

        let empty = credentials_profile(ServiceKind::Minio, "   ");
        assert!(matches!(
            HttpTarget::from_profile(&empty, &secrets),
            Err(CoreError::InvalidProfile(_))
        ));

        let unsupported = credentials_profile(ServiceKind::Minio, "ftp://minio.internal");
        assert!(matches!(
            HttpTarget::from_profile(&unsupported, &secrets),
            Err(CoreError::InvalidProfile(_))
        ));

        let scheme_only = credentials_profile(ServiceKind::Minio, "https://");
        assert!(matches!(
            HttpTarget::from_profile(&scheme_only, &secrets),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn build_client_uses_the_shared_configuration() {
        assert!(build_client().is_ok());
        assert!(build_client_with_cookies().is_ok());
    }

    #[test]
    fn basic_auth_sets_the_authorization_header() {
        let request = HttpAuth::new("admin", "s3cret")
            .apply(reqwest::Client::new().get("http://example.test/"))
            .build()
            .unwrap();
        let header = request
            .headers()
            .get(reqwest::header::AUTHORIZATION)
            .expect("authorization header");
        assert!(header.to_str().unwrap().starts_with("Basic "));
    }

    #[test]
    fn debug_output_redacts_the_password() {
        let debug = format!("{:?}", HttpAuth::new("admin", "s3cret"));
        assert!(debug.contains("admin"));
        assert!(!debug.contains("s3cret"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn encode_segment_is_strict_rfc3986() {
        assert_eq!(encode_segment(""), "");
        assert_eq!(encode_segment("AZaz09-._~"), "AZaz09-._~");
        assert_eq!(encode_segment("/"), "%2F");
        assert_eq!(encode_segment("folder/file.txt"), "folder%2Ffile.txt");
        assert_eq!(encode_segment(" "), "%20");
        assert_eq!(encode_segment("a b"), "a%20b");
        assert_eq!(encode_segment("a+b"), "a%2Bb");
        assert!(!encode_segment("a b").contains('+'));
        assert_eq!(encode_segment("a?b&c=d"), "a%3Fb%26c%3Dd");
        assert_eq!(encode_segment("é"), "%C3%A9");
        assert_eq!(encode_segment("100%"), "100%25");
    }

    #[test]
    fn unauthorized_and_forbidden_map_to_auth_errors() {
        assert!(matches!(
            map_status_error(reqwest::StatusCode::UNAUTHORIZED, "login required"),
            CoreError::Auth(message) if message.contains("401") && message.contains("login required")
        ));
        assert!(matches!(
            map_status_error(reqwest::StatusCode::FORBIDDEN, ""),
            CoreError::Auth(message) if message.contains("403")
        ));
    }

    #[test]
    fn other_statuses_map_to_provider_errors() {
        let err = map_status_error(reqwest::StatusCode::INTERNAL_SERVER_ERROR, "boom\nstack");
        assert!(matches!(
            err,
            CoreError::Provider(message)
                if message.contains("HTTP 500") && message.contains("boom stack")
        ));
    }

    #[test]
    fn error_bodies_are_truncated_to_the_limit() {
        let body = "x".repeat(1_000);
        let err = map_status_error(reqwest::StatusCode::BAD_GATEWAY, &body);
        let CoreError::Provider(message) = err else {
            panic!("expected a provider error");
        };
        let snippet = message
            .strip_prefix("HTTP 502: ")
            .expect("message includes the status code");
        assert_eq!(snippet.chars().count(), MAX_ERROR_BODY_CHARS);
        assert!(snippet.ends_with('…'));
    }

    #[tokio::test]
    async fn connect_errors_map_to_connection_errors() {
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("test client");
        let err = client
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .expect_err("nothing listens on port 1");
        let mapped = map_reqwest_error(err);
        assert!(
            matches!(mapped, CoreError::Connection(_)),
            "unexpected mapping: {mapped:?}"
        );
    }
}
