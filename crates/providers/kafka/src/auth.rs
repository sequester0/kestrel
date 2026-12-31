use crate::wire::Broker;
use kafka_protocol::messages::{SaslAuthenticateRequest, SaslHandshakeRequest};
use kestrel_core::{CoreError, CoreResult, KafkaAuth, KafkaSettings, SecretStore};
use rsasl::{
    callback::{Context, Request, SessionCallback, SessionData},
    prelude::*,
    property::OAuthBearerToken,
};
use serde::Deserialize;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub struct Auth {
    settings: KafkaSettings,
    secret: String,
    cached: Mutex<Option<(Instant, String)>>,
}

fn rejected() -> CoreError {
    CoreError::Auth("Kafka authentication failed. Check the credentials or token expiry.".into())
}

impl Auth {
    pub fn new(settings: KafkaSettings, store: &dyn SecretStore) -> CoreResult<Self> {
        let secret = match &settings.secret {
            Some(key) => store
                .get(key)?
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CoreError::SecretNotFound("Kafka credentials".into()))?,
            None => String::new(),
        };
        Ok(Self {
            settings,
            secret,
            cached: Mutex::new(None),
        })
    }

    pub async fn login(&self, broker: &mut Broker) -> CoreResult<()> {
        let mechanism = match self.settings.mechanism {
            KafkaAuth::None => return Ok(()),
            KafkaAuth::Plain => "PLAIN",
            KafkaAuth::ScramSha256 => "SCRAM-SHA-256",
            KafkaAuth::ScramSha512 => "SCRAM-SHA-512",
            KafkaAuth::Bearer | KafkaAuth::BearerFile | KafkaAuth::ClientCredentials => {
                "OAUTHBEARER"
            }
        };
        let handshake = broker
            .request(
                &SaslHandshakeRequest::default().with_mechanism(mechanism.into()),
                1,
                1,
            )
            .await?;
        if handshake.error_code != 0 {
            return Err(CoreError::Auth(format!(
                "Broker rejected {mechanism}. Check the Kafka listener and authentication method."
            )));
        }
        let config = match mechanism {
            "OAUTHBEARER" => SASLConfig::builder()
                .with_defaults()
                .with_callback(Bearer(self.token().await?))
                .map_err(|_| rejected())?,
            _ => SASLConfig::with_credentials(
                None,
                self.settings.username.clone(),
                self.secret.clone(),
            )
            .map_err(|_| rejected())?,
        };
        let name = Mechname::parse(mechanism.as_bytes()).map_err(|_| rejected())?;
        let mut session = SASLClient::new(config)
            .start_suggested(&[name])
            .map_err(|_| rejected())?;
        let mut challenge = None;
        for _ in 0..16 {
            let mut output = Vec::new();
            let state = session
                .step(challenge.as_deref(), &mut output)
                .map_err(|_| rejected())?;
            if !state.has_sent_message() {
                return if state.is_finished() {
                    Ok(())
                } else {
                    Err(rejected())
                };
            }
            let reply = authenticate(broker, output).await?;
            if state.is_finished() {
                return if reply.is_empty() {
                    Ok(())
                } else {
                    Err(rejected())
                };
            }
            challenge = Some(reply);
        }
        Err(rejected())
    }

    async fn token(&self) -> CoreResult<String> {
        if self.settings.mechanism == KafkaAuth::BearerFile {
            use std::io::Read;
            let mut token = String::new();
            std::fs::File::open(&self.settings.bearer_path)?
                .take(1024 * 1024 + 1)
                .read_to_string(&mut token)
                .map_err(|_| rejected())?;
            let value = token.trim();
            if token.len() > 1024 * 1024 || value.is_empty() || value.chars().any(char::is_control)
            {
                return Err(rejected());
            }
            return Ok(value.to_owned());
        }
        if self.settings.mechanism == KafkaAuth::Bearer {
            if self.secret.chars().any(char::is_control) {
                return Err(rejected());
            }
            return Ok(self.secret.clone());
        }
        let mut cached = self.cached.lock().await;
        if let Some((expires, token)) = cached.as_ref()
            && *expires > Instant::now()
        {
            return Ok(token.clone());
        }
        let mut form = vec![("grant_type", "client_credentials")];
        if !self.settings.scope.is_empty() {
            form.push(("scope", self.settings.scope.as_str()));
        }
        let mut response = kestrel_provider_http::build_client_without_redirects(true)?
            .post(&self.settings.token_endpoint)
            .basic_auth(&self.settings.username, Some(&self.secret))
            .form(&form)
            .send()
            .await
            .map_err(|_| rejected())?
            .error_for_status()
            .map_err(|_| rejected())?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| rejected())? {
            if bytes.len() + chunk.len() > 1024 * 1024 {
                return Err(rejected());
            }
            bytes.extend_from_slice(&chunk);
        }
        let token: Token = serde_json::from_slice(&bytes).map_err(|_| rejected())?;
        let lifetime = token.expires_in.unwrap_or(0);
        let token = token.access_token;
        if token.is_empty() || token.chars().any(char::is_control) {
            return Err(rejected());
        }
        let lifetime = lifetime.min(86400);
        let refresh = lifetime - (lifetime / 10).clamp(1, 60).min(lifetime);
        *cached = Some((Instant::now() + Duration::from_secs(refresh), token.clone()));
        Ok(token)
    }
}

async fn authenticate(broker: &mut Broker, output: Vec<u8>) -> CoreResult<bytes::Bytes> {
    let response = broker
        .request(
            &SaslAuthenticateRequest::default().with_auth_bytes(output.into()),
            0,
            2,
        )
        .await?;
    if response.error_code != 0 {
        return Err(rejected());
    }
    Ok(response.auth_bytes)
}

struct Bearer(String);
impl SessionCallback for Bearer {
    fn callback(
        &self,
        _: &SessionData,
        _: &Context,
        request: &mut Request<'_>,
    ) -> Result<(), SessionError> {
        request.satisfy::<OAuthBearerToken>(&self.0)?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    expires_in: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn token_file_supports_long_tokens_and_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let settings = KafkaSettings {
            mechanism: KafkaAuth::BearerFile,
            bearer_path: path.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let auth = Auth::new(settings, &kestrel_core::InMemorySecretStore::new()).unwrap();
        std::fs::write(&path, "a".repeat(4096)).unwrap();
        assert_eq!(auth.token().await.unwrap().len(), 4096);
        std::fs::write(&path, "new-token\n").unwrap();
        assert_eq!(auth.token().await.unwrap(), "new-token");
        std::fs::write(&path, "bad\nvalue").unwrap();
        assert!(auth.token().await.is_err());
    }
}
