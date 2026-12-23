//! TLS support for the PostgreSQL provider.
//!
//! Kestrel always uses `rustls` with the *ring* crypto provider so Windows builds never need
//! OpenSSL or `aws-lc`. The certificate policy follows the profile's [`TlsMode`]:
//!
//! - [`TlsMode::Disable`] builds no connector at all; the provider falls back to `NoTls`.
//! - [`TlsMode::Prefer`] and [`TlsMode::Require`] encrypt the connection when the server supports
//!   TLS but accept any certificate, matching libpq's `sslmode=prefer`/`require`.
//! - [`TlsMode::VerifyFull`] validates the certificate chain against the platform root store and
//!   checks the host name through rustls' default SNI verifier.

use std::sync::Arc;

use kestrel_core::{CoreError, CoreResult, TlsMode};
use rustls::RootCertStore;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio_postgres_rustls::MakeRustlsConnect;

/// Builds the connector used for a profile's TLS mode.
///
/// `Disable` returns `None` so the caller uses `tokio_postgres::NoTls`. `Prefer` and `Require`
/// share the certificate-agnostic connector; the difference between them is the `SslMode` stored
/// in the connection configuration (`Prefer` silently degrades to plaintext, `Require` fails).
pub fn make_connector(mode: TlsMode) -> CoreResult<Option<MakeRustlsConnect>> {
    match mode {
        TlsMode::Disable => Ok(None),
        TlsMode::Prefer | TlsMode::Require => Ok(Some(unverified_connector()?)),
        TlsMode::VerifyFull => Ok(Some(verified_connector()?)),
    }
}

/// Builds a connector that accepts any server certificate.
fn unverified_connector() -> CoreResult<MakeRustlsConnect> {
    let config = client_builder()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoCertVerification))
        .with_no_client_auth();

    tracing::debug!(
        "TLS enabled for PostgreSQL (rustls/ring, certificate verification disabled to match \
         libpq sslmode=prefer/require)"
    );
    Ok(MakeRustlsConnect::new(config))
}

/// Builds a connector that validates the server against the platform trust store and host name.
fn verified_connector() -> CoreResult<MakeRustlsConnect> {
    let native = rustls_native_certs::load_native_certs();
    for error in &native.errors {
        tracing::warn!("failed to load a platform root certificate: {error}");
    }

    let mut roots = RootCertStore::empty();
    let (added, ignored) = roots.add_parsable_certificates(native.certs);
    if added == 0 {
        return Err(CoreError::Internal(
            "no trusted root certificates were loaded from the platform certificate store"
                .to_string(),
        ));
    }
    if ignored > 0 {
        tracing::warn!("ignored {ignored} unparsable platform root certificate(s)");
    }

    let config = client_builder()?
        .with_root_certificates(roots)
        .with_no_client_auth();

    tracing::debug!(
        "TLS enabled for PostgreSQL (rustls/ring, {added} platform root certificate(s), host name \
         verification on)"
    );
    Ok(MakeRustlsConnect::new(config))
}

/// Starts a rustls client configuration with the ring provider.
fn client_builder() -> CoreResult<rustls::ConfigBuilder<ClientConfig, rustls::WantsVerifier>> {
    // `ring::default_provider` is deprecated upstream because it lacks post-quantum key exchange.
    // Kestrel intentionally pins ring: it keeps Windows builds free of OpenSSL and aws-lc. The
    // provider is chosen explicitly instead of relying on rustls feature unification.
    #[allow(deprecated)]
    let provider: Arc<CryptoProvider> = Arc::new(rustls::crypto::ring::default_provider());

    ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| CoreError::Internal(format!("TLS setup failed: {err}")))
}

/// Certificate verifier that accepts every certificate.
///
/// This matches libpq's `sslmode=prefer`/`require` behaviour: the connection is encrypted when
/// the server supports TLS, but a self-signed certificate is still accepted. It is deliberately
/// not used for [`TlsMode::VerifyFull`].
#[derive(Debug)]
struct NoCertVerification;

impl ServerCertVerifier for NoCertVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::ED25519,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disable_builds_no_connector() {
        assert!(make_connector(TlsMode::Disable).unwrap().is_none());
    }

    #[test]
    fn prefer_and_require_build_ring_connectors() {
        for mode in [TlsMode::Prefer, TlsMode::Require] {
            assert!(
                make_connector(mode).unwrap().is_some(),
                "{mode:?} must build a rustls connector"
            );
        }
    }

    #[test]
    fn verify_full_never_falls_back_to_plaintext() {
        // Minimal containers may not have a usable platform store. That is a hard error, never a
        // silent downgrade to an unverified connector.
        match make_connector(TlsMode::VerifyFull) {
            Ok(Some(_)) => {}
            Ok(None) => panic!("verify-full must never disable TLS"),
            Err(err) => assert!(matches!(err, CoreError::Internal(_)), "{err:?}"),
        }
    }
}
