//! Connection setup, query cancellation and driver error mapping.

use std::time::Duration;

use kestrel_core::{CoreError, CoreResult};
use mysql_async::prelude::Queryable as _;
use mysql_async::{Conn, DriverError, Error};

use crate::config::MySqlConfig;

/// Deadline for opening a connection, including the TLS handshake and authentication.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Deadline for asking the server to stop a query.
const KILL_TIMEOUT: Duration = Duration::from_secs(5);

/// Deadline for saying goodbye to the server.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Server error code of a statement stopped by `KILL QUERY`.
pub(crate) const ER_QUERY_INTERRUPTED: u16 = 1317;

/// Server error code of a statement the prepared statement protocol does not support.
pub(crate) const ER_UNSUPPORTED_PS: u16 = 1295;

/// Opens a connection.
///
/// With `read_only` the server itself rejects writes for the whole session.
pub(crate) async fn connect(config: &MySqlConfig, read_only: bool) -> CoreResult<Conn> {
    let work = async {
        let mut conn = match (Conn::new(config.opts()).await, config.plaintext_fallback()) {
            (Err(Error::Driver(DriverError::NoClientSslFlagFromServer)), Some(plaintext)) => {
                tracing::debug!("the MySQL server does not support TLS, connecting without it");
                Conn::new(plaintext).await?
            }
            (result, _) => result?,
        };
        if read_only {
            conn.query_drop("SET SESSION TRANSACTION READ ONLY").await?;
        }
        Ok(conn)
    };
    tokio::time::timeout(CONNECT_TIMEOUT, work)
        .await
        .map_err(|_| CoreError::Timeout)?
        .map_err(map_mysql_error)
}

/// Closes a connection without waiting long for an unresponsive server.
pub(crate) async fn close(conn: Conn) {
    match tokio::time::timeout(CLOSE_TIMEOUT, conn.disconnect()).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::debug!("failed to close the MySQL connection cleanly: {err}"),
        Err(_) => tracing::debug!("timed out while closing the MySQL connection"),
    }
}

/// Stops the statement running on connection `id`, leaving that connection open.
///
/// MySQL keeps executing a statement after its client goes away, so dropping the connection is
/// not enough.
pub(crate) async fn kill_query(config: &MySqlConfig, id: u32) -> CoreResult<()> {
    let work = async {
        let mut conn = connect(config, false).await?;
        let result = conn.query_drop(format!("KILL QUERY {id}")).await;
        close(conn).await;
        result.map_err(map_mysql_error)
    };
    tokio::time::timeout(KILL_TIMEOUT, work)
        .await
        .map_err(|_| CoreError::Timeout)?
}

/// Maps a driver error to a [`CoreError`] without leaking credentials.
///
/// Only `Display` output is used: the `Debug` form of some driver errors contains raw packets.
pub fn map_mysql_error(err: Error) -> CoreError {
    match err {
        Error::Server(err) => {
            let message = format!("{} (MySQL error {})", err.message, err.code);
            match err.code {
                // Access denied for the user, the database, a table, a column, a routine or an
                // administrative statement; expired or locked accounts.
                1044 | 1045 | 1142 | 1143 | 1227 | 1370 | 1698 | 1820 | 1862 | 3118 | 4151 => {
                    CoreError::Auth(message)
                }
                // Too many connections, blocked host, shutdown, killed or timed out connection.
                1040 | 1053 | 1129 | 1130 | 1203 | 1927 | 3169 | 4031 => {
                    CoreError::Connection(message)
                }
                1792 => CoreError::ReadOnlyViolation(message),
                _ => CoreError::Query(message),
            }
        }
        Error::Driver(DriverError::LocalInfile(_)) => {
            CoreError::Unsupported("LOAD DATA LOCAL INFILE is not supported")
        }
        // MySQL also answers unknown user names with a made-up plugin.
        Error::Driver(DriverError::UnknownAuthPlugin { name }) => CoreError::Auth(format!(
            "the server asked for the unsupported authentication plugin {name}; check the user name"
        )),
        other => CoreError::Connection(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use mysql_async::{IoError, LocalInfileError, ServerError};

    use super::*;

    fn server(code: u16) -> CoreError {
        map_mysql_error(Error::Server(ServerError {
            code,
            message: "message".to_string(),
            state: "HY000".to_string(),
        }))
    }

    #[test]
    fn server_errors_map_by_code() {
        assert!(matches!(server(1045), CoreError::Auth(_)));
        assert!(matches!(server(1040), CoreError::Connection(_)));
        assert!(matches!(server(1792), CoreError::ReadOnlyViolation(_)));
        match server(1064) {
            CoreError::Query(message) => assert_eq!(message, "message (MySQL error 1064)"),
            other => panic!("expected a query error, got {other:?}"),
        }
    }

    #[test]
    fn transport_errors_are_connection_failures() {
        let io = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        for err in [
            Error::Io(IoError::Io(io)),
            Error::Driver(DriverError::ConnectionClosed),
            Error::Driver(DriverError::NoClientSslFlagFromServer),
        ] {
            assert!(matches!(map_mysql_error(err), CoreError::Connection(_)));
        }
    }

    #[test]
    fn unknown_authentication_plugins_are_authentication_failures() {
        let err = DriverError::UnknownAuthPlugin {
            name: "sha256_password".to_string(),
        };
        assert!(matches!(map_mysql_error(err.into()), CoreError::Auth(_)));
    }

    #[test]
    fn local_infile_is_reported_as_unsupported() {
        assert!(matches!(
            map_mysql_error(LocalInfileError::NoHandler.into()),
            CoreError::Unsupported(_)
        ));
    }
}
