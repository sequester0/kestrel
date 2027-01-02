//! Snowflake SQL API error mapping.

use kestrel_core::{CoreError, CoreResult};
use kestrel_provider_http::reqwest::StatusCode;

const MAX_MESSAGE_CHARS: usize = 320;

/// Maps a Snowflake HTTP response failure to a Kestrel error.
pub fn map_snowflake_error(status: StatusCode, body: &str) -> CoreError {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|value| value.get("code"))
        .and_then(|code| {
            code.as_str()
                .map(str::to_string)
                .or_else(|| code.as_u64().map(|code| code.to_string()))
        })
        .unwrap_or_default();
    let message = parsed
        .as_ref()
        .and_then(|value| value.get("message"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| body_snippet(body));
    let sql_state = parsed
        .as_ref()
        .and_then(|value| value.get("sqlState"))
        .and_then(serde_json::Value::as_str);
    let request_id = parsed
        .as_ref()
        .and_then(|value| value.get("requestId"))
        .and_then(serde_json::Value::as_str);
    let detail = render_detail(&code, &message, sql_state, request_id);

    let lower = message.to_ascii_lowercase();
    let auth_code = code.starts_with("3901") || code == "390100";
    let permission_word = lower.contains("not authorized")
        || lower.contains("insufficient privilege")
        || lower.contains("permission denied")
        || lower.contains("access denied");
    let timeout_word = lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("statement timeout");

    if status == StatusCode::UNAUTHORIZED
        || status == StatusCode::FORBIDDEN
        || auth_code
        || permission_word
    {
        CoreError::Auth(detail)
    } else if status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::GATEWAY_TIMEOUT
        || timeout_word
    {
        CoreError::Timeout
    } else if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        CoreError::Provider(detail)
    } else {
        CoreError::Query(detail)
    }
}

/// Converts a successful status carrying a Snowflake error object into an error.
pub fn snowflake_error_in_body(body: &str) -> CoreResult<()> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Ok(());
    };
    let success = value.get("success").and_then(serde_json::Value::as_bool);
    if success == Some(false) {
        let message = value
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Snowflake reported an error");
        let code = value
            .get("code")
            .map(|code| {
                code.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| code.to_string())
            })
            .unwrap_or_default();
        if code.is_empty() {
            return Err(CoreError::Query(message.to_string()));
        }
        return Err(CoreError::Query(format!(
            "Snowflake error {code}: {message}"
        )));
    }
    Ok(())
}

fn render_detail(
    code: &str,
    message: &str,
    sql_state: Option<&str>,
    request_id: Option<&str>,
) -> String {
    let mut detail = String::new();
    if !code.is_empty() {
        detail.push_str("Snowflake error ");
        detail.push_str(code);
        detail.push_str(": ");
    } else {
        detail.push_str("Snowflake error: ");
    }
    detail.push_str(&truncate(message, MAX_MESSAGE_CHARS));
    if let Some(sql_state) = sql_state {
        detail.push_str(" [SQLSTATE ");
        detail.push_str(sql_state);
        detail.push(']');
    }
    if let Some(request_id) = request_id {
        detail.push_str(" [request ");
        detail.push_str(request_id);
        detail.push(']');
    }
    detail
}

fn body_snippet(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        "empty error response".to_string()
    } else {
        truncate(&collapsed, MAX_MESSAGE_CHARS)
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut shortened: String = text.chars().take(max_chars - 1).collect();
    shortened.push('…');
    shortened
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_and_status_errors_map_to_auth() {
        let err = map_snowflake_error(
            StatusCode::UNAUTHORIZED,
            r#"{"code":"390114","message":"Authentication token has expired"}"#,
        );
        assert!(matches!(err, CoreError::Auth(_)));
        let err = map_snowflake_error(
            StatusCode::FORBIDDEN,
            r#"{"code":"3001","message":"Insufficient privileges to operate on table"}"#,
        );
        assert!(matches!(err, CoreError::Auth(_)));
    }

    #[test]
    fn timeout_and_server_errors_map_like_other_providers() {
        let err = map_snowflake_error(
            StatusCode::REQUEST_TIMEOUT,
            r#"{"code":"000606","message":"Statement timed out"}"#,
        );
        assert!(matches!(err, CoreError::Timeout));
        let err = map_snowflake_error(
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"code":"000001","message":"Service unavailable"}"#,
        );
        assert!(matches!(err, CoreError::Provider(_)));
    }

    #[test]
    fn sql_errors_include_code_and_bounded_message() {
        let err = map_snowflake_error(
            StatusCode::BAD_REQUEST,
            r#"{"code":"001003","message":"SQL compilation error: syntax error","sqlState":"42000","requestId":"abc"}"#,
        );
        let text = err.to_string();
        assert!(matches!(err, CoreError::Query(_)));
        assert!(text.contains("001003"));
        assert!(text.contains("42000"));
        assert!(text.contains("abc"));
    }
}
