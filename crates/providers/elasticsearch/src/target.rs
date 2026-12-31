//! Endpoint, sign-in and TLS resolution for Elasticsearch profiles.

use std::fmt;

use kestrel_core::{
    AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretKey, SecretStore, TlsMode,
};
use kestrel_provider_http::reqwest::{
    self, RequestBuilder,
    header::{AUTHORIZATION, HeaderValue},
};
use kestrel_provider_http::{
    HttpAuth, HttpTarget, build_client_without_redirects, map_reqwest_error,
};

/// Credentials sent with every request, or none when the server runs with security disabled.
#[derive(Clone)]
pub struct Credentials(Option<SignIn>);

#[derive(Clone)]
struct SignIn {
    /// Password or API key, as the user entered it.
    secret: String,
    /// Complete `Authorization` header.
    header: HeaderValue,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            None => "Credentials(none)",
            Some(_) => "Credentials(<redacted>)",
        })
    }
}

impl Credentials {
    /// Credentials for a server that runs with security disabled.
    pub const NONE: Self = Self(None);

    fn from_profile(
        profile: &ConnectionProfile,
        secrets: &dyn SecretStore,
        client: &reqwest::Client,
    ) -> CoreResult<Self> {
        let (secret, header) = match &profile.auth {
            AuthMethod::Credentials { username, .. } if username.trim().is_empty() => {
                return Ok(Self::NONE);
            }
            AuthMethod::Credentials {
                username,
                secret_key,
            } => {
                let password = read_secret(secrets, secret_key)?;
                let header = basic_header(client, &HttpAuth::new(username.trim(), &password))?;
                (password, header)
            }
            AuthMethod::ApiToken { secret_key, .. } => {
                let key = read_secret(secrets, secret_key)?.trim().to_string();
                if key.is_empty() {
                    return Err(CoreError::Auth("the API key is empty".to_string()));
                }
                let mut header = HeaderValue::from_str(&format!("ApiKey {key}")).map_err(|_| {
                    CoreError::Auth(
                        "the API key contains characters that cannot be sent; paste the encoded \
                         key"
                        .to_string(),
                    )
                })?;
                header.set_sensitive(true);
                (key, header)
            }
            AuthMethod::Kafka { .. } | AuthMethod::WindowsAuth | AuthMethod::Kubeconfig { .. } => {
                return Err(CoreError::InvalidProfile(
                    "unsupported Elasticsearch sign-in method".to_string(),
                ));
            }
        };
        Ok(Self(Some(SignIn { secret, header })))
    }

    /// Adds the credentials to `request`.
    pub fn apply(&self, request: RequestBuilder) -> RequestBuilder {
        match &self.0 {
            None => request,
            Some(sign_in) => request.header(AUTHORIZATION, sign_in.header.clone()),
        }
    }

    /// Removes the credentials from text that the server sent, before it becomes an error.
    ///
    /// Covers the secret itself and the encoded form that the `Authorization` header carries.
    pub fn redact(&self, text: &str) -> String {
        let Some(sign_in) = &self.0 else {
            return text.to_string();
        };
        let encoded = sign_in
            .header
            .to_str()
            .ok()
            .and_then(|header| header.split_once(' '))
            .map_or("", |(_, encoded)| encoded);
        [encoded, &sign_in.secret]
            .into_iter()
            .filter(|secret| !secret.is_empty())
            .fold(text.to_string(), |text, secret| {
                text.replace(secret, "<redacted>")
            })
    }
}

/// Lets the HTTP client encode the header, so that it is known before the first request.
fn basic_header(client: &reqwest::Client, auth: &HttpAuth) -> CoreResult<HeaderValue> {
    auth.apply(client.get("http://localhost"))
        .build()
        .map_err(map_reqwest_error)?
        .headers()
        .get(AUTHORIZATION)
        .cloned()
        .ok_or_else(|| CoreError::Internal("the sign-in header is missing".to_string()))
}

fn read_secret(secrets: &dyn SecretStore, key: &SecretKey) -> CoreResult<String> {
    secrets
        .get(key)?
        .ok_or_else(|| CoreError::SecretNotFound(key.to_string()))
}

/// Everything needed to send a request to one cluster.
#[derive(Debug, Clone)]
pub struct Target {
    /// Base URL without a trailing slash or credentials.
    pub base_url: String,
    /// Credentials sent with every request.
    pub credentials: Credentials,
    /// HTTP client configured for the profile's TLS mode.
    pub client: reqwest::Client,
}

impl Target {
    /// Resolves `profile` without any network I/O.
    pub fn from_profile(
        profile: &ConnectionProfile,
        secrets: &dyn SecretStore,
    ) -> CoreResult<Self> {
        profile.validate()?;
        let mut resolved = profile.clone();
        resolved.host = host_with_scheme(&profile.host, profile.tls)?;
        let client = build_client_without_redirects(profile.tls != TlsMode::Require)?;
        Ok(Self {
            base_url: HttpTarget::endpoint(&resolved)?.base_url,
            credentials: Credentials::from_profile(profile, secrets, &client)?,
            client,
        })
    }
}

/// Adds the scheme that the TLS mode implies, and refuses a scheme that contradicts it.
///
/// A host without a scheme uses `https://` unless TLS is disabled, so credentials are never sent
/// in plaintext unless the user asks for it. `Prefer` never falls back to plaintext.
fn host_with_scheme(host: &str, tls: TlsMode) -> CoreResult<String> {
    let host = host.trim();
    let scheme = host
        .split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase());
    match (scheme.as_deref(), tls) {
        (None, TlsMode::Disable) => Ok(format!("http://{host}")),
        (None, _) => Ok(format!("https://{host}")),
        (Some("http"), TlsMode::Require | TlsMode::VerifyFull) => Err(CoreError::InvalidProfile(
            format!("an http:// URL cannot use TLS mode {}", tls.label()),
        )),
        (Some("https"), TlsMode::Disable) => Err(CoreError::InvalidProfile(
            "an https:// URL cannot use TLS mode Disable".to_string(),
        )),
        _ => Ok(host.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use kestrel_core::{Environment, InMemorySecretStore, ServiceKind};
    use uuid::Uuid;

    use super::*;

    fn profile(host: &str, tls: TlsMode, auth: AuthMethod) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "search",
            ServiceKind::Elasticsearch,
            Environment::Dev,
            host,
            auth,
        );
        profile.tls = tls;
        profile
    }

    fn no_sign_in() -> AuthMethod {
        AuthMethod::Credentials {
            username: String::new(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        }
    }

    fn base_url(host: &str, tls: TlsMode) -> CoreResult<String> {
        let secrets = InMemorySecretStore::new();
        Target::from_profile(&profile(host, tls, no_sign_in()), &secrets).map(|t| t.base_url)
    }

    #[test]
    fn a_host_without_a_scheme_uses_https_unless_tls_is_disabled() {
        for tls in [TlsMode::Prefer, TlsMode::Require, TlsMode::VerifyFull] {
            assert_eq!(
                base_url("es.internal", tls).unwrap(),
                "https://es.internal:9200"
            );
        }
        assert_eq!(
            base_url("es.internal", TlsMode::Disable).unwrap(),
            "http://es.internal:9200"
        );
    }

    #[test]
    fn a_scheme_that_contradicts_the_tls_mode_is_refused() {
        assert!(base_url("http://es.internal", TlsMode::VerifyFull).is_err());
        assert!(base_url("HTTP://es.internal", TlsMode::Require).is_err());
        assert!(base_url("https://es.internal", TlsMode::Disable).is_err());
        assert_eq!(
            base_url("http://localhost", TlsMode::Prefer).unwrap(),
            "http://localhost:9200"
        );
        assert_eq!(
            base_url("https://es.internal:443/search/", TlsMode::Prefer).unwrap(),
            "https://es.internal/search"
        );
    }

    #[test]
    fn a_missing_password_or_key_is_reported() {
        let secret_key = SecretKey::for_profile(Uuid::new_v4());
        for auth in [
            AuthMethod::Credentials {
                username: "elastic".to_string(),
                secret_key: secret_key.clone(),
            },
            AuthMethod::ApiToken {
                username: None,
                secret_key,
            },
        ] {
            let result = Target::from_profile(
                &profile("es.internal", TlsMode::Prefer, auth),
                &InMemorySecretStore::new(),
            );
            assert!(matches!(result, Err(CoreError::SecretNotFound(_))));
        }
    }

    #[test]
    fn debug_output_never_contains_the_secret() {
        let secret_key = SecretKey::for_profile(Uuid::new_v4());
        let secrets = InMemorySecretStore::new();
        secrets.set(&secret_key, "hunter2").unwrap();
        for auth in [
            AuthMethod::Credentials {
                username: "elastic".to_string(),
                secret_key: secret_key.clone(),
            },
            AuthMethod::ApiToken {
                username: None,
                secret_key,
            },
        ] {
            let target =
                Target::from_profile(&profile("es.internal", TlsMode::Prefer, auth), &secrets)
                    .unwrap();
            assert!(!format!("{target:?}").contains("hunter2"));
        }
    }

    #[test]
    fn a_blank_api_key_is_refused() {
        let secret_key = SecretKey::for_profile(Uuid::new_v4());
        let secrets = InMemorySecretStore::new();
        secrets.set(&secret_key, "  ").unwrap();
        let auth = AuthMethod::ApiToken {
            username: None,
            secret_key,
        };
        let result = Target::from_profile(&profile("es.internal", TlsMode::Prefer, auth), &secrets);
        assert!(matches!(result, Err(CoreError::Auth(_))));
    }
}
