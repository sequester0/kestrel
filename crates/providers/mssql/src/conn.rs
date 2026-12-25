//! TCP/TDS connection setup and driver error mapping.
//!
//! tiberius is runtime independent and expects a `futures` `AsyncRead`/`AsyncWrite`. A Tokio
//! `TcpStream` wrapped with `compat_write()` provides both. Named instances are resolved through
//! the SQL Browser service by `TcpStream::connect_named`.

use std::time::Duration;

use kestrel_core::{CoreError, CoreResult};
use tiberius::error::Error as TiberiusError;
use tiberius::{Client, Config, SqlBrowser};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

/// Client type used throughout the provider.
pub type MssqlClient = Client<Compat<TcpStream>>;

/// Deadline for TCP and TDS connection setup.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Opens a TDS connection, following a single server routing redirect.
pub async fn connect(config: &Config) -> CoreResult<MssqlClient> {
    let mut current = config.clone();
    let mut direct = false;

    for attempt in 0..2 {
        let stream = connect_tcp(&current, direct).await?;
        let result = tokio::time::timeout(
            CONNECT_TIMEOUT,
            Client::connect(current.clone(), stream.compat_write()),
        )
        .await
        .map_err(|_| CoreError::Timeout)?;

        match result {
            Ok(client) => return Ok(client),
            Err(TiberiusError::Routing { host, port }) if attempt == 0 => {
                tracing::info!(%host, port, "SQL Server redirected the connection");
                current.host(host);
                current.port(port);
                // `Config` has no public way to clear `instance_name`; connect directly to the
                // routed address instead of asking the SQL Browser again.
                direct = true;
            }
            Err(err) => return Err(map_tiberius_error(err)),
        }
    }

    Err(CoreError::Connection(
        "SQL Server requested more than one routing redirect".to_string(),
    ))
}

/// Opens the raw TCP stream for the first connection or a routed retry.
async fn connect_tcp(config: &Config, direct: bool) -> CoreResult<TcpStream> {
    let address = config.get_addr();
    let stream = if direct {
        tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address.as_str()))
            .await
            .map_err(|_| CoreError::Timeout)?
            .map_err(|err| {
                CoreError::Connection(format!("could not connect to {address}: {err}"))
            })?
    } else {
        // `connect_named` is also the plain path when no instance name is configured; it resolves
        // the host, skips the SQL Browser lookup and disables Nagle's algorithm.
        tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect_named(config))
            .await
            .map_err(|_| CoreError::Timeout)?
            .map_err(map_tiberius_error)?
    };

    stream
        .set_nodelay(true)
        .map_err(|err| CoreError::Connection(format!("could not configure the socket: {err}")))?;
    Ok(stream)
}

/// Maps a tiberius error to a [`CoreError`] without leaking credentials.
pub fn map_tiberius_error(err: TiberiusError) -> CoreError {
    match err {
        TiberiusError::Server(token) => {
            let message = token.message().to_string();
            match token.code() {
                18456 | 18452 | 4060 => {
                    CoreError::Auth(format!("SQL Server authentication failed: {message}"))
                }
                229 | 230 | 916 => {
                    CoreError::Auth(format!("SQL Server permission denied: {message}"))
                }
                code => CoreError::Query(format!("{message} (SQL Server error {code})")),
            }
        }
        TiberiusError::Tls(message) => CoreError::Connection(format!("TLS error: {message}")),
        TiberiusError::Routing { host, port } => CoreError::Connection(format!(
            "SQL Server requested a connection to {host}:{port}"
        )),
        other => CoreError::Connection(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_and_protocol_errors_are_connection_failures() {
        assert!(matches!(
            map_tiberius_error(TiberiusError::Routing {
                host: "other".to_string(),
                port: 1433,
            }),
            CoreError::Connection(_)
        ));
        assert!(matches!(
            map_tiberius_error(TiberiusError::Protocol("bad packet".into())),
            CoreError::Connection(_)
        ));
    }

    #[test]
    fn tls_errors_are_connection_failures() {
        assert!(matches!(
            map_tiberius_error(TiberiusError::Tls("handshake failed".to_string())),
            CoreError::Connection(_)
        ));
    }
}
