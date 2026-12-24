//! Mapping of `mongodb` driver errors into [`CoreError`] and redaction of connection URIs.

use kestrel_core::CoreError;
use mongodb::error::{Error, ErrorKind, WriteFailure};

/// Extracts the server error code from a driver error, when one is present.
pub(crate) fn server_code(error: &Error) -> Option<i32> {
    match error.kind.as_ref() {
        ErrorKind::Command(command) => Some(command.code),
        ErrorKind::Write(WriteFailure::WriteError(write)) => Some(write.code),
        ErrorKind::Write(WriteFailure::WriteConcernError(concern)) => Some(concern.code),
        ErrorKind::InsertMany(error) => error
            .write_errors
            .as_ref()
            .and_then(|errors| errors.first())
            .map(|error| error.code)
            .or_else(|| error.write_concern_error.as_ref().map(|error| error.code)),
        _ => std::error::Error::source(error)
            .and_then(|source| source.downcast_ref::<Error>())
            .and_then(server_code),
    }
}

/// Maps a `mongodb` driver error into a Kestrel [`CoreError`].
///
/// Any MongoDB URI embedded in the message is removed before it is returned so credentials and
/// host lists are never echoed back through the UI or logs.
pub(crate) fn map_error(error: Error) -> CoreError {
    let message = redact_mongo_uris(&error.to_string());
    let code = server_code(&error);
    let authentication = matches!(error.kind.as_ref(), ErrorKind::Authentication { .. });
    let connection = matches!(
        error.kind.as_ref(),
        ErrorKind::ServerSelection { .. } | ErrorKind::Io(_) | ErrorKind::DnsResolve { .. }
    );
    classify(authentication, connection, code, message)
}

fn classify(
    authentication_kind: bool,
    connection_kind: bool,
    code: Option<i32>,
    message: String,
) -> CoreError {
    if authentication_kind || code == Some(18) {
        return CoreError::Auth(message);
    }

    if connection_kind {
        return CoreError::Connection(message);
    }

    if code == Some(50) {
        return CoreError::Timeout;
    }

    if let Some(code) = code
        && matches!(code, 10107 | 13435 | 10058)
    {
        return CoreError::Query(format!(
            "MongoDB server is not primary (code {code}); connect to the writable primary"
        ));
    }

    CoreError::Query(message)
}

/// Removes `mongodb://...` and `mongodb+srv://...` substrings from a message.
pub(crate) fn redact_mongo_uris(message: &str) -> String {
    const SCHEMES: [&str; 2] = ["mongodb+srv://", "mongodb://"];

    let bytes = message.as_bytes();
    let mut output = String::with_capacity(message.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        let mut found: Option<(usize, usize)> = None;
        for scheme in SCHEMES {
            if let Some(offset) = find_ascii_case_insensitive(&bytes[cursor..], scheme.as_bytes()) {
                let start = cursor + offset;
                if found.is_none_or(|(best, _)| start < best) {
                    found = Some((start, scheme.len()));
                }
            }
        }
        let Some((start, scheme_len)) = found else {
            output.push_str(&message[cursor..]);
            break;
        };
        output.push_str(&message[cursor..start]);
        output.push_str("[redacted]");
        let mut end = start + scheme_len;
        while end < bytes.len() {
            let byte = bytes[end];
            if byte.is_ascii_whitespace()
                || matches!(byte, b'"' | b'\'' | b'<' | b'>' | b')' | b'}' | b'`')
            {
                break;
            }
            end += 1;
        }
        cursor = end;
    }
    output
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use std::io;

    use serde_json::json;

    use super::*;

    fn command_error(code: i32, message: &str) -> Error {
        let command: mongodb::error::CommandError = serde_json::from_value(json!({
            "code": code,
            "codeName": "Test",
            "errmsg": message,
        }))
        .expect("valid command error JSON");
        ErrorKind::Command(command).into()
    }

    #[test]
    fn authentication_errors_map_to_auth() {
        let mapped = classify(
            true,
            false,
            None,
            redact_mongo_uris("bad credentials for mongodb://user:secret@db.example.net/app"),
        );
        assert!(matches!(mapped, CoreError::Auth(_)), "{mapped:?}");
        let message = mapped.to_string();
        assert!(!message.contains("secret"), "{message}");
        assert!(!message.contains("db.example.net"), "{message}");
        assert!(!message.contains("mongodb://"), "{message}");

        let code_error = command_error(18, "Authentication failed for mongodb+srv://h1/db");
        let mapped = map_error(code_error);
        assert!(matches!(mapped, CoreError::Auth(_)), "{mapped:?}");
        assert!(!mapped.to_string().contains("h1"));
    }

    #[test]
    fn network_errors_map_to_connection() {
        let mapped = classify(
            false,
            true,
            None,
            redact_mongo_uris("no server at mongodb://h1:27017,h2:27017/app?replicaSet=rs0"),
        );
        assert!(matches!(mapped, CoreError::Connection(_)), "{mapped:?}");
        assert!(!mapped.to_string().contains("h1"));
        assert!(!mapped.to_string().contains("h2"));

        let io_error: Error = ErrorKind::Io(std::sync::Arc::new(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "refused",
        )))
        .into();
        assert!(matches!(map_error(io_error), CoreError::Connection(_)));

        let mapped = classify(
            false,
            true,
            None,
            "failed to resolve cluster0.example.net".to_string(),
        );
        assert!(matches!(mapped, CoreError::Connection(_)));
    }

    #[test]
    fn server_codes_map_to_timeout_not_primary_and_query() {
        assert!(matches!(
            map_error(command_error(50, "operation exceeded time limit")),
            CoreError::Timeout
        ));

        for code in [10107, 13435, 10058] {
            let mapped = map_error(command_error(code, "not primary or secondary"));
            match mapped {
                CoreError::Query(message) => {
                    assert!(message.contains("not primary"), "{message}");
                    assert!(message.contains(&code.to_string()), "{message}");
                }
                other => panic!("unexpected mapping for {code}: {other:?}"),
            }
        }

        let namespace = map_error(command_error(26, "ns not found"));
        assert!(matches!(namespace, CoreError::Query(_)), "{namespace:?}");
    }

    #[test]
    fn uri_redaction_handles_multiple_uris_and_case() {
        let message = "connect failed: MONGODB://u:p@a.example.net/db and \
                       mongodb+srv://x:y@cluster.example.net/app?retryWrites=true (timeout)";
        let redacted = redact_mongo_uris(message);
        assert!(!redacted.contains("u:p"));
        assert!(!redacted.contains("a.example.net"));
        assert!(!redacted.contains("cluster.example.net"));
        assert!(!redacted.to_ascii_lowercase().contains("mongodb://"));
        assert!(!redacted.to_ascii_lowercase().contains("mongodb+srv://"));
        assert!(redacted.contains("connect failed:"));
        assert!(redacted.contains("(timeout)"));
        assert_eq!(redact_mongo_uris("plain message"), "plain message");
    }

    #[test]
    fn server_code_reads_command_and_write_errors() {
        let command = command_error(13, "not authorized");
        assert_eq!(server_code(&command), Some(13));
        let io_error: Error = ErrorKind::Io(std::sync::Arc::new(io::Error::other("boom"))).into();
        assert_eq!(server_code(&io_error), None);
    }
}
