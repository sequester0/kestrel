//! Best-effort redaction of secret-like values from tool output sent to the model or UI.

const REDACTED: &str = "[REDACTED]";
const REDACTED_JWT: &str = "[REDACTED_JWT]";
const REDACTED_PRIVATE_KEY: &str = "[REDACTED_PRIVATE_KEY]";

const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "pass",
    "secret",
    "client_secret",
    "secret_key",
    "private_key",
    "api_key",
    "apikey",
    "api-key",
    "token",
    "access_token",
    "refresh_token",
    "auth_token",
];

/// Redacts common secret shapes from `input`.
pub(crate) fn redact_secrets(input: &str) -> String {
    let pem_redacted = redact_pem_blocks(input);
    let url_redacted = redact_url_credentials(&pem_redacted);
    let bearer_redacted = redact_bearer_tokens(&url_redacted);
    let jwt_redacted = redact_jwts(&bearer_redacted);
    redact_key_values(&jwt_redacted)
}

fn redact_pem_blocks(input: &str) -> String {
    const BEGIN: &str = "-----BEGIN ";
    const PRIVATE_MARKER: &str = "PRIVATE KEY-----";
    const END: &str = "-----END ";

    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0usize;
    let mut search_from = 0usize;

    while let Some(rel) = input[search_from..].find(BEGIN) {
        let begin = search_from + rel;
        let marker_start = begin + BEGIN.len();
        let Some(rel_private) = input[marker_start..].find(PRIVATE_MARKER) else {
            search_from = marker_start;
            continue;
        };
        let marker_end = marker_start + rel_private + PRIVATE_MARKER.len();
        if input[begin..marker_end].contains(['\n', '\r']) {
            search_from = marker_start;
            continue;
        }

        let Some(rel_end_begin) = input[marker_end..].find(END) else {
            out.push_str(&input[copy_from..begin]);
            out.push_str(REDACTED_PRIVATE_KEY);
            copy_from = input.len();
            break;
        };
        let end_begin = marker_end + rel_end_begin;
        let end_marker_start = end_begin + END.len();
        let Some(rel_end_private) = input[end_marker_start..].find(PRIVATE_MARKER) else {
            out.push_str(&input[copy_from..begin]);
            out.push_str(REDACTED_PRIVATE_KEY);
            copy_from = input.len();
            break;
        };
        let block_end = end_marker_start + rel_end_private + PRIVATE_MARKER.len();
        out.push_str(&input[copy_from..begin]);
        out.push_str(REDACTED_PRIVATE_KEY);
        copy_from = block_end;
        search_from = block_end;
    }
    out.push_str(&input[copy_from..]);
    out
}

fn is_url_authority_end(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '/' | '?' | '#' | '"' | '\'' | '<' | '>' | ')' | '}' | ',' | ';'
        )
}

fn redact_url_credentials(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0usize;
    let mut search_from = 0usize;

    while let Some(rel) = input[search_from..].find("://") {
        let separator = search_from + rel;
        let authority_start = separator + 3;
        if authority_start >= input.len() {
            break;
        }
        let authority_len = input[authority_start..]
            .find(is_url_authority_end)
            .unwrap_or(input.len() - authority_start);
        let authority_end = authority_start + authority_len;
        let authority = &input[authority_start..authority_end];

        if let Some(at) = authority.rfind('@') {
            let userinfo = &authority[..at];
            if let Some(colon) = userinfo.find(':') {
                let password = &userinfo[colon + 1..];
                if !password.is_empty() && !password.starts_with("[REDACTED") {
                    out.push_str(&input[copy_from..authority_start + colon + 1]);
                    out.push_str(REDACTED);
                    copy_from = authority_start + at;
                }
            }
        }
        search_from = authority_end;
        if search_from >= input.len() {
            break;
        }
    }
    out.push_str(&input[copy_from..]);
    out
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    if from >= haystack.len() {
        return None;
    }
    let lower = haystack[from..].to_ascii_lowercase();
    lower.find(needle).map(|offset| from + offset)
}

fn word_char_before(input: &str, position: usize) -> bool {
    input[..position]
        .chars()
        .next_back()
        .is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
}

fn is_bearer_token_end(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ',' | ';' | ')' | ']' | '}' | '"' | '\'')
}

fn redact_bearer_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0usize;
    let mut search_from = 0usize;

    while let Some(position) = find_ascii_case_insensitive(input, "bearer", search_from) {
        let after_word = position + "bearer".len();
        if word_char_before(input, position)
            || input[after_word..]
                .chars()
                .next()
                .is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
        {
            search_from = after_word;
            continue;
        }
        let Some(first_ws) = input[after_word..].chars().next() else {
            break;
        };
        if !first_ws.is_whitespace() {
            search_from = after_word;
            continue;
        }
        let mut token_start = after_word;
        while token_start < input.len() {
            let ch = input[token_start..].chars().next().unwrap_or_default();
            if !ch.is_whitespace() {
                break;
            }
            token_start += ch.len_utf8();
        }
        if token_start >= input.len() {
            break;
        }

        let next = input[token_start..].chars().next().unwrap_or_default();
        if next == '"' || next == '\'' {
            let quote = next;
            let content_start = token_start + quote.len_utf8();
            let content_end = input[content_start..]
                .find(quote)
                .map(|offset| content_start + offset)
                .unwrap_or(input.len());
            let content = &input[content_start..content_end];
            if content.is_empty() || content.starts_with("[REDACTED") {
                search_from = content_end;
                continue;
            }
            out.push_str(&input[copy_from..content_start]);
            out.push_str(REDACTED);
            copy_from = content_end;
            search_from = content_end;
            continue;
        }

        let mut token_end = token_start;
        while token_end < input.len() {
            let ch = input[token_end..].chars().next().unwrap_or_default();
            if is_bearer_token_end(ch) {
                break;
            }
            token_end += ch.len_utf8();
        }
        if token_end == token_start {
            search_from = after_word;
            continue;
        }
        let token = &input[token_start..token_end];
        if !token.starts_with("[REDACTED") {
            out.push_str(&input[copy_from..token_start]);
            out.push_str(REDACTED);
            copy_from = token_end;
        }
        search_from = token_end;
    }
    out.push_str(&input[copy_from..]);
    out
}

fn is_jwt_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')
}

fn redact_jwts(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0usize;
    let mut search_from = 0usize;

    while let Some(rel) = input[search_from..].find("eyJ") {
        let start = search_from + rel;
        if start > 0 && word_char_before(input, start) {
            search_from = start + 3;
            continue;
        }
        let mut end = start;
        while end < input.len() {
            let ch = input[end..].chars().next().unwrap_or_default();
            if !is_jwt_char(ch) {
                break;
            }
            end += ch.len_utf8();
        }
        while end > start && input[..end].ends_with('.') {
            end -= 1;
        }
        let token = &input[start..end];
        let segments: Vec<&str> = token.split('.').collect();
        let looks_like_jwt =
            segments.len() >= 3 && segments.iter().all(|segment| !segment.is_empty());
        if looks_like_jwt {
            out.push_str(&input[copy_from..start]);
            out.push_str(REDACTED_JWT);
            copy_from = end;
            search_from = end;
        } else {
            search_from = start + 3;
        }
    }
    out.push_str(&input[copy_from..]);
    out
}

fn is_sensitive_key(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    SENSITIVE_KEYS.contains(&lower.as_str())
        || SENSITIVE_KEYS.iter().any(|key| {
            lower
                .strip_suffix(key)
                .is_some_and(|prefix| prefix.ends_with('_') || prefix.ends_with('-'))
        })
}

/// Returns whether a field name, secret key or Redis key looks secret-bearing.
///
/// Matches delimiter-separated sensitive segments (`db:password:1`, `user_token`) as well as
/// unambiguous substrings (`userPassword`, `apikey`) without over-matching short words like
/// `pass` inside ordinary words.
pub(crate) fn is_sensitive_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if is_sensitive_key(&lower) {
        return true;
    }
    if lower
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|segment| !segment.is_empty())
        .any(is_sensitive_key)
    {
        return true;
    }
    const UNAMBIGUOUS_PATTERNS: &[&str] = &[
        "password",
        "passwd",
        "secret",
        "token",
        "api_key",
        "apikey",
        "api-key",
        "private_key",
        "privatekey",
        "credential",
    ];
    UNAMBIGUOUS_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

struct QuoteStart {
    quote: char,
    escaped: bool,
    content_start: usize,
}

/// Returns the opening quote at `index`, accepting plain (`"`) and backslash-escaped (`\"`)
/// delimiters as produced by JSON embedded inside log lines.
fn quote_start(input: &str, index: usize) -> Option<QuoteStart> {
    let mut chars = input[index..].chars();
    let first = chars.next()?;
    if first == '"' || first == '\'' {
        return Some(QuoteStart {
            quote: first,
            escaped: false,
            content_start: index + first.len_utf8(),
        });
    }
    if first == '\\' {
        let second = chars.next()?;
        if second == '"' || second == '\'' {
            return Some(QuoteStart {
                quote: second,
                escaped: true,
                content_start: index + first.len_utf8() + second.len_utf8(),
            });
        }
    }
    None
}

fn closing_quote_len(input: &str, position: usize, opening: &QuoteStart) -> Option<usize> {
    let rest = &input[position..];
    if opening.escaped
        && let Some(after_backslash) = rest.strip_prefix('\\')
        && after_backslash.starts_with(opening.quote)
    {
        return Some(1 + opening.quote.len_utf8());
    }
    rest.starts_with(opening.quote)
        .then(|| opening.quote.len_utf8())
}

fn find_quote_end(input: &str, content_start: usize, quote: char, escaped: bool) -> Option<usize> {
    let mut index = content_start;
    while index < input.len() {
        let ch = input[index..].chars().next()?;
        if ch == quote {
            return Some(index);
        }
        if ch == '\\' {
            let after = index + ch.len_utf8();
            if after < input.len() {
                let next = input[after..].chars().next()?;
                if escaped && next == quote {
                    return Some(index);
                }
                index = after + next.len_utf8();
                continue;
            }
        }
        index += ch.len_utf8();
    }
    None
}

fn key_token_end(input: &str, start: usize) -> Option<usize> {
    let first = input[start..].chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut end = start + first.len_utf8();
    while end < input.len() {
        let ch = input[end..].chars().next().unwrap_or_default();
        if !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
            break;
        }
        end += ch.len_utf8();
    }
    Some(end)
}

fn skip_inline_whitespace(input: &str, start: usize) -> usize {
    let mut index = start;
    while index < input.len() {
        let ch = input[index..].chars().next().unwrap_or_default();
        if ch == ' ' || ch == '\t' {
            index += ch.len_utf8();
        } else {
            break;
        }
    }
    index
}

fn is_unquoted_value_end(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ';' | ',' | '&' | ')' | ']' | '}' | '"' | '\'' | '|' | '\r' | '\n'
        )
}

/// If a key at `key_end` is followed by `=`/`:` and a non-empty value, returns the value span
/// to replace.
fn key_value_span(input: &str, key_end: usize) -> Option<(usize, usize)> {
    let mut index = skip_inline_whitespace(input, key_end);
    let separator = input[index..].chars().next()?;
    if separator != '=' && separator != ':' {
        return None;
    }
    index += separator.len_utf8();
    index = skip_inline_whitespace(input, index);
    if index >= input.len() {
        return None;
    }
    if let Some(opening) = quote_start(input, index) {
        let content_end =
            find_quote_end(input, opening.content_start, opening.quote, opening.escaped)
                .unwrap_or(input.len());
        if content_end == opening.content_start {
            return None;
        }
        let content = &input[opening.content_start..content_end];
        if content.starts_with("[REDACTED") {
            return None;
        }
        return Some((opening.content_start, content_end));
    }
    let first = input[index..].chars().next()?;
    if first == '\r' || first == '\n' {
        return None;
    }
    let mut end = index;
    while end < input.len() {
        let ch = input[end..].chars().next().unwrap_or_default();
        if is_unquoted_value_end(ch) {
            break;
        }
        end += ch.len_utf8();
    }
    if end == index {
        return None;
    }
    if input[index..end].starts_with("[REDACTED") {
        return None;
    }
    Some((index, end))
}

fn redact_key_values(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0usize;
    let mut index = 0usize;

    while index < input.len() {
        if let Some(opening) = quote_start(input, index) {
            let token_start = opening.content_start;
            let candidate = key_token_end(input, token_start).and_then(|token_end| {
                let quote_len = closing_quote_len(input, token_end, &opening)?;
                if !is_sensitive_key(&input[token_start..token_end]) {
                    return None;
                }
                key_value_span(input, token_end + quote_len)
            });
            if let Some((value_start, value_end)) = candidate {
                out.push_str(&input[copy_from..value_start]);
                out.push_str(REDACTED);
                copy_from = value_end;
                index = value_end;
            } else {
                index += input[index..].chars().next().map_or(1, char::len_utf8);
            }
            continue;
        }
        let ch = input[index..].chars().next().unwrap_or_default();
        if ch.is_ascii_alphabetic() || ch == '_' {
            if let Some(token_end) = key_token_end(input, index)
                && is_sensitive_key(&input[index..token_end])
                && let Some((value_start, value_end)) = key_value_span(input, token_end)
            {
                out.push_str(&input[copy_from..value_start]);
                out.push_str(REDACTED);
                copy_from = value_end;
                index = value_end;
                continue;
            }
            index = key_token_end(input, index).unwrap_or(index + ch.len_utf8());
            continue;
        }
        index += ch.len_utf8();
    }
    out.push_str(&input[copy_from..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_jwt_tokens() {
        let input =
            "authorization failed for eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.signature_abc-123.";
        let redacted = redact_secrets(input);
        assert!(!redacted.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(redacted.contains(REDACTED_JWT));
        assert!(redacted.ends_with('.'));
    }

    #[test]
    fn redacts_bearer_tokens() {
        let redacted = redact_secrets("Authorization: Bearer sk-super-secret-token\nnext line");
        assert_eq!(redacted, "Authorization: Bearer [REDACTED]\nnext line");
        let quoted = redact_secrets("header bearer \"abc123\" done");
        assert_eq!(quoted, "header bearer \"[REDACTED]\" done");
    }

    #[test]
    fn redacts_private_key_pem_blocks() {
        let input = "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIBOgIBAAJBAK\nabc==\n-----END RSA PRIVATE KEY-----\nafter";
        let redacted = redact_secrets(input);
        assert_eq!(redacted, format!("before\n{REDACTED_PRIVATE_KEY}\nafter"));
        let unclosed = "x -----BEGIN PRIVATE KEY-----\nabc";
        let redacted = redact_secrets(unclosed);
        assert!(redacted.contains(REDACTED_PRIVATE_KEY));
        assert!(!redacted.contains("abc"));
    }

    #[test]
    fn redacts_password_and_key_value_patterns() {
        let redacted = redact_secrets("Server=db;User Id=app;Password=hunter2;Database=app");
        assert!(redacted.contains("Password=[REDACTED]"));
        assert!(!redacted.contains("hunter2"));

        let json =
            redact_secrets(r#"{"user":"app","password":"secret value","api_key": "abc123"}"#);
        assert_eq!(
            json,
            r#"{"user":"app","password":"[REDACTED]","api_key": "[REDACTED]"}"#
        );

        let logs = redact_secrets("password=topsecret token: abc123 secret=xyz api_key=key1");
        assert!(!logs.contains("topsecret"));
        assert!(!logs.contains("abc123"));
        assert!(!logs.contains("xyz"));
        assert!(!logs.contains("key1"));

        let db = redact_secrets("db_password=foo client_secret=bar pwd:baz");
        assert!(!db.contains("foo"));
        assert!(!db.contains("bar"));
        assert!(!db.contains("baz"));
    }

    #[test]
    fn redacts_connection_string_credentials() {
        let redacted = redact_secrets("postgres://app_user:s3cr3t@db.internal:5432/app?ssl=true");
        assert_eq!(
            redacted,
            "postgres://app_user:[REDACTED]@db.internal:5432/app?ssl=true"
        );
    }

    #[test]
    fn redacts_escaped_quotes_in_serialized_json() {
        let input = r#"payload={\"user\":\"alice\",\"password\":\"hunter2\"}"#;
        let redacted = redact_secrets(input);
        assert!(redacted.contains("alice"), "{redacted}");
        assert!(!redacted.contains("hunter2"), "{redacted}");
        assert!(
            redacted.contains(r#"\"password\":\"[REDACTED]\""#),
            "{redacted}"
        );

        let unquoted = redact_secrets(r#"token=\"abc123\" next"#);
        assert!(!unquoted.contains("abc123"), "{unquoted}");
        assert!(unquoted.contains("[REDACTED]"), "{unquoted}");
    }

    #[test]
    fn classifies_sensitive_names_for_keys_and_fields() {
        assert!(is_sensitive_name("db:password:1"));
        assert!(is_sensitive_name("session_token"));
        assert!(is_sensitive_name("userPassword"));
        assert!(is_sensitive_name("db:api-key"));
        assert!(is_sensitive_name("credentials:7"));
        assert!(!is_sensitive_name("user:1"));
        assert!(!is_sensitive_name("compass"));
        assert!(!is_sensitive_name(""));
    }

    #[test]
    fn leaves_ordinary_text_and_sql_untouched() {
        let input = "SELECT id, password FROM users WHERE name = 'alice'";
        assert_eq!(redact_secrets(input), input);
        let plain = "Query succeeded in 42 ms; 3 rows returned.";
        assert_eq!(redact_secrets(plain), plain);
    }
}
