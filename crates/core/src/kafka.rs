//! Read-only Kafka capability and connection settings.
use crate::{ConnectionProfile, ConnectionProvider, CoreError, CoreResult, SecretKey, TlsMode};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KafkaAuth {
    #[default]
    None,
    Plain,
    ScramSha256,
    ScramSha512,
    Bearer,
    ClientCredentials,
    BearerFile,
}

impl KafkaAuth {
    pub const ALL: [Self; 7] = [
        Self::None,
        Self::Plain,
        Self::ScramSha256,
        Self::ScramSha512,
        Self::Bearer,
        Self::ClientCredentials,
        Self::BearerFile,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Plain => "SASL PLAIN",
            Self::ScramSha256 => "SCRAM-SHA-256",
            Self::ScramSha512 => "SCRAM-SHA-512",
            Self::Bearer => "OAuth bearer token",
            Self::ClientCredentials => "OAuth client credentials",
            Self::BearerFile => "OAuth token file",
        }
    }

    pub fn needs_secret(self) -> bool {
        !matches!(self, Self::None | Self::BearerFile)
    }

    pub fn needs_username(self) -> bool {
        matches!(
            self,
            Self::Plain | Self::ScramSha256 | Self::ScramSha512 | Self::ClientCredentials
        )
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KafkaSettings {
    pub mechanism: KafkaAuth,
    pub username: String,
    pub secret: Option<SecretKey>,
    pub ca_path: String,
    pub certificate_path: String,
    pub client_key_path: String,
    pub bearer_path: String,
    pub token_endpoint: String,
    pub scope: String,
}

impl KafkaSettings {
    pub(crate) fn validate(&self, profile: &ConnectionProfile) -> CoreResult<()> {
        profile.kafka_brokers()?;

        let invalid = |message: &str| CoreError::InvalidProfile(message.into());
        if !profile.read_only {
            return Err(invalid("Kafka browsing requires a read-only profile"));
        }
        if profile.tls != TlsMode::VerifyFull
            && (profile.tls != TlsMode::Disable
                || !matches!(self.mechanism, KafkaAuth::None)
                || !self.certificate_path.is_empty()
                || !self.ca_path.is_empty())
        {
            return Err(invalid(
                "Kafka requires verified TLS for credentials and certificates",
            ));
        }
        if self.mechanism.needs_username() && self.username.trim().is_empty() {
            return Err(invalid("Enter a Kafka username or OAuth client ID"));
        }
        if self.mechanism.needs_secret() != self.secret.is_some() {
            return Err(invalid("Check the Kafka credential reference"));
        }
        if self.client_key_path.is_empty() != self.certificate_path.is_empty() {
            return Err(invalid(
                "Provide both the client certificate and a separate private key",
            ));
        }
        if self.mechanism == KafkaAuth::ClientCredentials
            && (!self.token_endpoint.starts_with("https://")
                || self.token_endpoint.contains(['@', '?', '#']))
        {
            return Err(invalid(
                "Use an HTTPS OAuth token endpoint without embedded credentials",
            ));
        }
        if self.mechanism == KafkaAuth::BearerFile && self.bearer_path.is_empty() {
            return Err(invalid("Choose an OAuth bearer token file"));
        }
        if [
            &self.client_key_path,
            &self.bearer_path,
            &self.ca_path,
            &self.certificate_path,
        ]
        .iter()
        .any(|path| path.contains(['\n', '\r', '\0']) || path.contains("-----BEGIN "))
        {
            return Err(invalid("Enter a file path instead of file contents"));
        }
        Ok(())
    }
}

impl ConnectionProfile {
    pub fn kafka_brokers(&self) -> CoreResult<Vec<(String, u16)>> {
        self.host
            .split(',')
            .map(|broker| {
                let broker = broker.trim();
                if broker.is_empty()
                    || broker.contains(['/', '@', '?', '#', '\\'])
                    || broker.chars().any(char::is_whitespace)
                {
                    return Err(CoreError::InvalidProfile(
                        "Enter comma-separated Kafka broker addresses".into(),
                    ));
                }
                let (host, port) = crate::profile::split_network_host_port(broker)?;
                let port = port.or(self.port).unwrap_or(9092);
                if host.is_empty()
                    || port == 0
                    || broker.starts_with('[') && host.parse::<std::net::Ipv6Addr>().is_err()
                {
                    return Err(CoreError::InvalidProfile(
                        "Invalid Kafka broker address".into(),
                    ));
                }
                if host.contains(['[', ']'])
                    || host.contains(':') && host.parse::<std::net::Ipv6Addr>().is_err()
                {
                    return Err(CoreError::InvalidProfile(
                        "Invalid Kafka broker address".into(),
                    ));
                }
                Ok((host.to_owned(), port))
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KafkaPartition {
    pub id: i32,
    pub leader: i32,
    pub replicas: Vec<i32>,
    pub earliest: i64,
    /// Exclusive upper bound.
    pub latest: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KafkaSeek {
    Latest,
    Offset(i64),
    TimestampMillis(i64),
}

/// Record contents deliberately omit Debug and serialization.
pub struct KafkaRecord {
    pub offset: i64,
    pub timestamp_ms: i64,
    pub key: Option<Vec<u8>>,
    pub headers: Vec<(String, Option<Vec<u8>>)>,
    pub value: Option<Vec<u8>>,
}

pub struct KafkaPage {
    pub records: Vec<KafkaRecord>,
    pub next_offset: Option<i64>,
    pub truncated: bool,
}

#[async_trait]
pub trait KafkaProvider: ConnectionProvider {
    async fn list_topics(&self) -> CoreResult<Vec<String>>;
    async fn partitions(&self, topic: &str) -> CoreResult<Vec<KafkaPartition>>;
    async fn records(&self, topic: &str, partition: i32, seek: KafkaSeek) -> CoreResult<KafkaPage>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AuthMethod, Environment, ServiceKind};

    fn profile() -> ConnectionProfile {
        ConnectionProfile::new(
            "test",
            ServiceKind::Kafka,
            Environment::Dev,
            "alpha:1234, beta, [::1]:9093",
            AuthMethod::Kafka {
                settings: Box::default(),
            },
        )
    }

    #[test]
    fn bootstrap_addresses_and_tls_defaults() {
        let mut profile = profile();
        assert_eq!(profile.tls, TlsMode::VerifyFull);
        assert_eq!(
            profile.kafka_brokers().unwrap(),
            vec![
                ("alpha".into(), 1234),
                ("beta".into(), 9092),
                ("::1".into(), 9093)
            ]
        );
        for host in [
            "",
            ",",
            "alpha:0",
            "[x]:2",
            "host:",
            "rediss://host",
            "user:pass@host",
            "a,,b",
            "[::1",
        ] {
            profile.host = host.into();
            assert!(profile.validate().is_err(), "{host}");
        }
    }

    #[test]
    fn credentials_and_client_identity_require_verified_tls() {
        for mechanism in KafkaAuth::ALL {
            let mut profile = profile();
            profile.auth = AuthMethod::Kafka {
                settings: Box::new(KafkaSettings {
                    mechanism,
                    username: "user".into(),
                    secret: mechanism
                        .needs_secret()
                        .then(|| SecretKey::for_profile(profile.id)),
                    token_endpoint: "https://login.example/token".into(),
                    bearer_path: "token.txt".into(),
                    ..Default::default()
                }),
            };
            profile.validate().unwrap();
            let json = serde_json::to_string(&profile).unwrap();
            assert_eq!(
                serde_json::from_str::<ConnectionProfile>(&json).unwrap(),
                profile
            );
            profile.tls = TlsMode::Disable;
            assert_eq!(
                profile.validate().is_ok(),
                matches!(mechanism, KafkaAuth::None)
            );
        }
    }
}
