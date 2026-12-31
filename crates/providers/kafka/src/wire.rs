use bytes::{Bytes, BytesMut};
use kafka_protocol::{
    messages::{
        ApiVersionsRequest, RequestHeader, ResponseHeader, api_versions_response::ApiVersion,
    },
    protocol::{Decodable, Encodable, HeaderVersion, Request},
};
use kestrel_core::{CoreError, CoreResult, KafkaSettings};
use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};
use tokio_rustls::TlsConnector;

const MAX_FRAME: usize = 16 * 1024 * 1024;
trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

pub struct Broker {
    stream: Box<dyn Stream>,
    versions: Vec<ApiVersion>,
    correlation: i32,
}

pub fn tls(settings: &KafkaSettings) -> CoreResult<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    if settings.ca_path.is_empty() {
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    } else {
        roots.add_parsable_certificates(certificates(&settings.ca_path)?);
    }
    if roots.is_empty() {
        return Err(CoreError::InvalidConfig(
            "No valid Kafka root certificates".into(),
        ));
    }
    #[allow(deprecated)]
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|_| CoreError::InvalidConfig("Kafka TLS configuration failed".into()))?
            .with_root_certificates(roots);
    let config = if !settings.client_key_path.is_empty() {
        let private_key =
            PrivateKeyDer::from_pem_file(&settings.client_key_path).map_err(|_| {
                CoreError::InvalidConfig(
                    "Cannot read the Kafka client private key. Check the PEM file path and format."
                        .into(),
                )
            })?;
        config
            .with_client_auth_cert(certificates(&settings.certificate_path)?, private_key)
            .map_err(|_| {
                CoreError::InvalidConfig(
                    "Check the Kafka client certificate and private key".into(),
                )
            })?
    } else {
        config.with_no_client_auth()
    };
    Ok(Arc::new(config))
}

fn certificates(path: &str) -> CoreResult<Vec<rustls::pki_types::CertificateDer<'static>>> {
    CertificateDer::pem_file_iter(path)
        .map_err(|_| CoreError::InvalidConfig("Cannot open the Kafka certificate file".into()))?
        .collect::<Result<_, _>>()
        .map_err(|_| CoreError::InvalidConfig("Invalid Kafka PEM certificate".into()))
}

pub fn invalid() -> CoreError {
    CoreError::Provider("Invalid Kafka response".into())
}

impl Broker {
    pub async fn connect(
        address: &(String, u16),
        tls: Option<&Arc<ClientConfig>>,
    ) -> CoreResult<Self> {
        let (host, port) = address;
        let socket = tokio::time::timeout(
            Duration::from_secs(5),
            TcpStream::connect((host.as_str(), *port)),
        )
        .await
        .map_err(|_| CoreError::Timeout)??;
        let stream: Box<dyn Stream> = if let Some(config) = tls {
            let name = ServerName::try_from(host.clone())
                .map_err(|_| CoreError::InvalidProfile("Invalid Kafka TLS hostname".into()))?;
            Box::new(TlsConnector::from(config.clone()).connect(name,socket).await
                .map_err(|_|CoreError::Connection("Kafka TLS handshake failed. Check the broker hostname, CA and client certificate.".into()))?)
        } else {
            Box::new(socket)
        };
        let mut broker = Self {
            stream,
            versions: Vec::new(),
            correlation: 0,
        };
        let response = broker.exchange(&ApiVersionsRequest::default(), 0).await?;
        if response.error_code != 0 {
            return Err(invalid());
        }
        broker.versions = response.api_keys;
        Ok(broker)
    }

    pub async fn request<R: Request>(
        &mut self,
        request: &R,
        min: i16,
        max: i16,
    ) -> CoreResult<R::Response> {
        let version = self
            .versions
            .iter()
            .find(|v| v.api_key == R::KEY)
            .filter(|v| v.min_version <= max.min(R::VERSIONS.max))
            .map(|v| v.max_version.min(max).min(R::VERSIONS.max))
            .filter(|version| *version >= min.max(R::VERSIONS.min))
            .ok_or(CoreError::Unsupported(
                "Broker does not support the required Kafka API version",
            ))?;
        self.exchange(request, version).await
    }

    async fn exchange<R: Request>(&mut self, request: &R, version: i16) -> CoreResult<R::Response> {
        self.correlation = self.correlation.wrapping_add(1);
        let header = RequestHeader::default()
            .with_request_api_key(R::KEY)
            .with_request_api_version(version)
            .with_client_id(Some("kestrel".into()))
            .with_correlation_id(self.correlation);
        let mut bytes = BytesMut::new();
        header
            .encode(&mut bytes, R::header_version(version))
            .map_err(|_| invalid())?;
        request.encode(&mut bytes, version).map_err(|_| invalid())?;
        self.stream.write_u32(bytes.len() as u32).await?;
        self.stream.write_all(&bytes).await?;
        self.stream.flush().await?;
        let len = self.stream.read_u32().await? as usize;
        if !(4..=MAX_FRAME).contains(&len) {
            return Err(CoreError::Provider(
                "Kafka response exceeds the frame limit or is malformed".into(),
            ));
        }
        let mut body = vec![0; len];
        self.stream.read_exact(&mut body).await?;
        let mut body = Bytes::from(body);
        let header = ResponseHeader::decode(&mut body, R::Response::header_version(version))
            .map_err(|_| invalid())?;
        if header.correlation_id != self.correlation {
            return Err(invalid());
        }
        R::Response::decode(&mut body, version).map_err(|_| invalid())
    }
}
