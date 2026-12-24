//! Best-effort redaction of secret-like values from tool output sent to the model or UI.

const REDACTED: &str = "[REDACTED]";
const REDACTED_JWT: &str = "[REDACTED_JWT]";
const REDACTED_PRIVATE_KEY: &str = "[REDACTED_PRIVATE_KEY]";
const REDACTED_EMAIL: &str = "[REDACTED_EMAIL]";
const REDACTED_IBAN: &str = "[REDACTED_IBAN]";
const REDACTED_CARD: &str = "[REDACTED_CARD]";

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
    let key_value_redacted = redact_key_values(&jwt_redacted);
    let email_redacted = redact_emails(&key_value_redacted);
    let iban_redacted = redact_ibans(&email_redacted);
    redact_credit_cards(&iban_redacted)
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

fn identifier_words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();
    for (index, &ch) in chars.iter().enumerate() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        if !current.is_empty() && ch.is_ascii_uppercase() {
            let previous = chars[index - 1];
            let next_is_lower = chars
                .get(index + 1)
                .is_some_and(|next| next.is_ascii_lowercase());
            let camel_boundary = previous.is_ascii_lowercase()
                || previous.is_ascii_digit()
                || (previous.is_ascii_uppercase() && next_is_lower);
            if camel_boundary {
                words.push(std::mem::take(&mut current));
            }
        }
        current.push(ch.to_ascii_lowercase());
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

const PII_STATUS_MARKERS: &[&str] = &[
    "verified",
    "unverified",
    "confirmed",
    "count",
    "total",
    "sent",
    "enabled",
    "disabled",
    "valid",
    "invalid",
    "status",
    "flag",
    "exists",
    "present",
    "has",
    "is",
    "was",
    "were",
    "pending",
    "failed",
    "bounced",
    "opened",
    "clicked",
    "subscribed",
];

const TECHNICAL_ADDRESS_QUALIFIERS: &[&str] = &[
    "ip",
    "mac",
    "server",
    "host",
    "socket",
    "bind",
    "listen",
    "source",
    "destination",
    "return",
    "memory",
    "network",
    "remote",
    "url",
    "uri",
    "proxy",
    "gateway",
    "interface",
    "peer",
];

fn is_pii_name(name: &str) -> bool {
    let words = identifier_words(name);
    if words.is_empty() {
        return false;
    }
    let joined = words.join("");
    let has_status = words
        .iter()
        .any(|word| PII_STATUS_MARKERS.contains(&word.as_str()));
    let has_word = |target: &str| words.iter().any(|word| word == target);
    let has_sequence = |sequence: &[&str]| {
        words.windows(sequence.len()).any(|window| {
            window
                .iter()
                .zip(sequence)
                .all(|(word, expected)| word.as_str() == *expected)
        })
    };

    if matches!(
        joined.as_str(),
        "email"
            | "phonenumber"
            | "tckimlik"
            | "nationalid"
            | "taxid"
            | "creditcard"
            | "cardnumber"
            | "birthdate"
            | "dateofbirth"
            | "homeaddress"
            | "streetaddress"
            | "billingaddress"
            | "shippingaddress"
    ) {
        return !has_status;
    }
    if matches!(
        joined.as_str(),
        "dob" | "ssn" | "tckn" | "vkn" | "iban" | "cvv" | "cvc" | "passport"
    ) {
        return !has_status;
    }
    if has_word("email") || has_sequence(&["e", "mail"]) {
        return !has_status;
    }
    if has_word("phone") || has_word("mobile") || has_word("gsm") {
        return !has_status;
    }
    if has_word("ssn")
        || has_word("tckn")
        || has_word("vkn")
        || has_word("iban")
        || has_word("cvv")
        || has_word("cvc")
        || has_word("passport")
        || has_word("dob")
    {
        return !has_status;
    }
    if has_sequence(&["tc", "kimlik"])
        || has_sequence(&["national", "id"])
        || has_sequence(&["tax", "id"])
        || has_sequence(&["credit", "card"])
        || has_sequence(&["card", "number"])
        || has_sequence(&["birth", "date"])
        || has_sequence(&["date", "of", "birth"])
    {
        return !has_status;
    }
    if has_word("address") {
        let technical = words
            .iter()
            .any(|word| TECHNICAL_ADDRESS_QUALIFIERS.contains(&word.as_str()));
        return !technical && !has_status;
    }
    false
}

/// Returns whether a field name, secret key or Redis key looks secret- or PII-bearing.
///
/// Matches delimiter-separated sensitive segments (`db:password:1`, `user_token`) as well as
/// unambiguous substrings (`userPassword`, `apikey`) without over-matching short words like
/// `pass` inside ordinary words. PII names such as `email`, `phoneNumber`, `tckn`, `iban` and
/// `billing_address` are detected case-insensitively across `snake_case`, `kebab-case` and
/// `camelCase`, while status/audit fields such as `email_verified` or technical fields such as
/// `ip_address` are intentionally left alone.
pub(crate) fn is_sensitive_name(name: &str) -> bool {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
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
    if UNAMBIGUOUS_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
    {
        return true;
    }
    is_pii_name(trimmed)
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

fn is_email_local_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '%' | '+' | '-')
}

fn is_email_domain_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.')
}

fn valid_email_local(local: &str) -> bool {
    !local.is_empty()
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local.chars().any(|ch| ch.is_ascii_alphanumeric())
}

fn valid_email_domain(domain: &str) -> bool {
    let labels = domain.split('.').collect::<Vec<_>>();
    if labels.len() < 2 {
        return false;
    }
    if labels.iter().any(|label| {
        label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
    }) {
        return false;
    }
    labels
        .last()
        .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|ch| ch.is_ascii_alphabetic()))
}

fn redact_emails(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0usize;
    let mut search_from = 0usize;

    while let Some(relative) = input[search_from..].find('@') {
        let at = search_from + relative;
        let mut start = at;
        while start > 0 {
            let Some(ch) = input[..start].chars().next_back() else {
                break;
            };
            if is_email_local_char(ch) {
                start -= ch.len_utf8();
            } else {
                break;
            }
        }
        let mut end = at + 1;
        while end < input.len() {
            let Some(ch) = input[end..].chars().next() else {
                break;
            };
            if is_email_domain_char(ch) {
                end += ch.len_utf8();
            } else {
                break;
            }
        }
        while end > at + 1 && input[..end].ends_with('.') {
            end -= 1;
        }
        let local = &input[start..at];
        let domain = &input[at + 1..end];
        let preceded_by_scheme = input[..start].ends_with("://");
        let already_redacted = input[start..end].starts_with("[REDACTED");
        if start >= copy_from
            && start < at
            && end > at + 1
            && !preceded_by_scheme
            && !already_redacted
            && valid_email_local(local)
            && valid_email_domain(domain)
        {
            out.push_str(&input[copy_from..start]);
            out.push_str(REDACTED_EMAIL);
            copy_from = end;
            search_from = end;
        } else {
            search_from = at + 1;
        }
    }
    out.push_str(&input[copy_from..]);
    out
}

fn has_iban_prefix(input: &str) -> bool {
    let mut chars = input.chars();
    let (Some(first), Some(second), Some(third), Some(fourth)) =
        (chars.next(), chars.next(), chars.next(), chars.next())
    else {
        return false;
    };
    first.is_ascii_uppercase()
        && second.is_ascii_uppercase()
        && third.is_ascii_digit()
        && fourth.is_ascii_digit()
}

fn is_valid_iban(compact: &str) -> bool {
    if !(15..=34).contains(&compact.len()) {
        return false;
    }
    let bytes = compact.as_bytes();
    if !(bytes[0].is_ascii_uppercase()
        && bytes[1].is_ascii_uppercase()
        && bytes[2].is_ascii_digit()
        && bytes[3].is_ascii_digit())
    {
        return false;
    }
    if !bytes
        .iter()
        .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
    {
        return false;
    }
    let mut remainder = 0u32;
    for &byte in bytes[4..].iter().chain(bytes[..4].iter()) {
        if byte.is_ascii_digit() {
            remainder = (remainder * 10 + u32::from(byte - b'0')) % 97;
        } else {
            let value = u32::from(byte - b'A') + 10;
            remainder = (remainder * 100 + value) % 97;
        }
    }
    remainder == 1
}

fn redact_ibans(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0usize;
    let mut index = 0usize;

    while index < input.len() {
        let boundary_before = input[..index]
            .chars()
            .next_back()
            .is_none_or(|ch| !ch.is_ascii_alphanumeric());
        if boundary_before && index >= copy_from && has_iban_prefix(&input[index..]) {
            let mut end = index;
            while end < input.len() {
                let Some(ch) = input[end..].chars().next() else {
                    break;
                };
                if ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == ' ' {
                    end += ch.len_utf8();
                } else {
                    break;
                }
            }
            while end > index && input[..end].ends_with(' ') {
                end -= 1;
            }
            let boundary_after = input[end..]
                .chars()
                .next()
                .is_none_or(|ch| !ch.is_ascii_alphanumeric());
            let candidate = &input[index..end];
            let compact = candidate
                .chars()
                .filter(|ch| *ch != ' ')
                .collect::<String>();
            if boundary_after
                && !candidate.contains("  ")
                && !candidate.starts_with("[REDACTED")
                && is_valid_iban(&compact)
            {
                out.push_str(&input[copy_from..index]);
                out.push_str(REDACTED_IBAN);
                copy_from = end;
                index = end;
                continue;
            }
        }
        let Some(ch) = input[index..].chars().next() else {
            break;
        };
        index += ch.len_utf8();
    }
    out.push_str(&input[copy_from..]);
    out
}

fn passes_luhn(digits: &[u8]) -> bool {
    let mut sum = 0u32;
    let mut double = false;
    for &digit in digits.iter().rev() {
        let mut value = u32::from(digit - b'0');
        if double {
            value *= 2;
            if value > 9 {
                value -= 9;
            }
        }
        sum += value;
        double = !double;
    }
    sum.is_multiple_of(10)
}

fn redact_credit_cards(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0usize;
    let mut index = 0usize;

    while index < input.len() {
        let Some(ch) = input[index..].chars().next() else {
            break;
        };
        let boundary_before = input[..index]
            .chars()
            .next_back()
            .is_none_or(|previous| !previous.is_ascii_digit());
        if ch.is_ascii_digit() && boundary_before && index >= copy_from {
            let mut end = index;
            let mut scan = index;
            let mut digits = Vec::with_capacity(19);
            while scan < input.len() {
                let Some(current) = input[scan..].chars().next() else {
                    break;
                };
                if current.is_ascii_digit() {
                    digits.push(current as u8);
                    scan += current.len_utf8();
                    end = scan;
                    continue;
                }
                if (current == ' ' || current == '-') && !digits.is_empty() {
                    let after_separator = scan + current.len_utf8();
                    let next_is_digit = input[after_separator..]
                        .chars()
                        .next()
                        .is_some_and(|next| next.is_ascii_digit());
                    if next_is_digit {
                        scan = after_separator;
                        continue;
                    }
                }
                break;
            }
            let boundary_after = input[end..]
                .chars()
                .next()
                .is_none_or(|next| !next.is_ascii_digit());
            if (13..=19).contains(&digits.len())
                && boundary_after
                && !input[index..end].starts_with("[REDACTED")
                && passes_luhn(&digits)
            {
                out.push_str(&input[copy_from..index]);
                out.push_str(REDACTED_CARD);
                copy_from = end;
                index = end;
                continue;
            }
            if end > index {
                index = end;
                continue;
            }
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
    fn detects_pii_column_and_field_names() {
        for name in [
            "email",
            "user_email",
            "emailAddress",
            "email_address",
            "e_mail",
            "phone",
            "phoneNumber",
            "phone_number",
            "mobile",
            "gsm",
            "ssn",
            "tckn",
            "tc_kimlik",
            "tcKimlik",
            "national_id",
            "tax_id",
            "vkn",
            "iban",
            "credit_card",
            "creditCard",
            "card_number",
            "cardNumber",
            "cvv",
            "cvc",
            "passport",
            "passport_number",
            "birth_date",
            "birthDate",
            "date_of_birth",
            "dob",
            "home_address",
            "street_address",
            "billing_address",
            "shippingAddress",
            "address",
        ] {
            assert!(is_sensitive_name(name), "{name} must be sensitive");
        }
    }

    #[test]
    fn does_not_flag_non_pii_metadata_or_status_names() {
        for name in [
            "ip_address",
            "ipAddress",
            "IPAddress",
            "mac_address",
            "MACAddress",
            "server_address",
            "host_address",
            "socket_address",
            "bind_address",
            "listen_address",
            "source_address",
            "destination_address",
            "return_address",
            "email_verified",
            "emailVerified",
            "email_confirmed",
            "email_count",
            "email_sent",
            "email_enabled",
            "phone_verified",
            "phoneVerified",
            "has_email",
            "hasEmail",
            "is_email_verified",
            "isEmailVerified",
            "order_id",
            "created_at",
        ] {
            assert!(!is_sensitive_name(name), "{name} must not be sensitive");
        }
    }

    #[test]
    fn redacts_email_addresses() {
        assert_eq!(
            redact_secrets("Contact alice@example.com for details."),
            "Contact [REDACTED_EMAIL] for details."
        );
        assert_eq!(
            redact_secrets("a@b.co, first.last+tag@sub.example.co.uk"),
            "[REDACTED_EMAIL], [REDACTED_EMAIL]"
        );
        assert_eq!(
            redact_secrets(r#"{"email":"alice@example.com"}"#),
            r#"{"email":"[REDACTED_EMAIL]"}"#
        );
        assert_eq!(
            redact_secrets("amqp://user@rabbitmq:5672"),
            "amqp://user@rabbitmq:5672"
        );
        assert_eq!(
            redact_secrets("postgres://app_user:[REDACTED]@db.internal:5432/app"),
            "postgres://app_user:[REDACTED]@db.internal:5432/app"
        );
        assert_eq!(
            redact_secrets("local.at.example.com"),
            "local.at.example.com"
        );
    }

    #[test]
    fn redacts_valid_ibans() {
        assert_eq!(
            redact_secrets("IBAN TR330006100519786457841326 approved"),
            "IBAN [REDACTED_IBAN] approved"
        );
        assert_eq!(
            redact_secrets("Pay to DE89 3704 0044 0532 0130 00 on Monday"),
            "Pay to [REDACTED_IBAN] on Monday"
        );
        assert_eq!(
            redact_secrets("invalid TR330006100519786457841327 stays"),
            "invalid TR330006100519786457841327 stays"
        );
        assert_eq!(
            redact_secrets("short DE89 3704 stays"),
            "short DE89 3704 stays"
        );
    }

    #[test]
    fn redacts_luhn_valid_card_numbers_only() {
        for input in [
            "card 4111 1111 1111 1111 ok",
            "card 4111-1111-1111-1111 ok",
            "card 4111111111111111 ok",
            "card 5555 5555 5555 4444 ok",
        ] {
            let redacted = redact_secrets(input);
            assert_eq!(redacted, "card [REDACTED_CARD] ok", "{input}: {redacted}");
        }
        for untouched in [
            "id 4111111111111112 stays",
            "id 1234567890123456 stays",
            "uuid 123e4567-e89b-12d3-a456-426614174000 stays",
            "ts 1700000000000 stays",
            "order 1234567890123 stays",
        ] {
            assert_eq!(redact_secrets(untouched), untouched);
        }
    }

    #[test]
    fn leaves_ordinary_text_and_sql_untouched() {
        let input = "SELECT id, password FROM users WHERE name = 'alice'";
        assert_eq!(redact_secrets(input), input);
        let plain = "Query succeeded in 42 ms; 3 rows returned.";
        assert_eq!(redact_secrets(plain), plain);
    }
}
