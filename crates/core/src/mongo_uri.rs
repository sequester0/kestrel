//! Pure helpers for MongoDB connection URIs.
//!
//! Profiles never store credentials inside the host URI. These helpers parse, sanitize and
//! rebuild `mongodb://` / `mongodb+srv://` URIs so the UI, importers and validation can share one
//! implementation without depending on a MongoDB driver.

/// Returns true when `s` is a `mongodb://` or `mongodb+srv://` URI (scheme comparison is
/// case-insensitive).
pub fn is_mongo_uri(s: &str) -> bool {
    let trimmed = s.trim();
    let Some(position) = trimmed.find("://") else {
        return false;
    };
    let scheme = &trimmed[..position];
    scheme.eq_ignore_ascii_case("mongodb") || scheme.eq_ignore_ascii_case("mongodb+srv")
}

/// Returns true when `s` is a `mongodb+srv://` URI (case-insensitive).
pub fn is_srv_uri(s: &str) -> bool {
    let trimmed = s.trim();
    let Some(position) = trimmed.find("://") else {
        return false;
    };
    trimmed[..position].eq_ignore_ascii_case("mongodb+srv")
}

/// Returns true when the URI authority contains a `userinfo@` section.
pub fn has_userinfo(uri: &str) -> bool {
    let trimmed = uri.trim();
    let Some(scheme_end) = trimmed.find("://") else {
        return false;
    };
    let after_scheme = &trimmed[scheme_end + 3..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    after_scheme[..authority_end].contains('@')
}

/// Strips any `userinfo@` section from a MongoDB URI.
///
/// Returns `(sanitized_uri, percent_decoded_user, percent_decoded_password)`. When the URI has no
/// userinfo the sanitized URI equals the trimmed input and both credentials are `None`.
pub fn split_userinfo(uri: &str) -> Result<(String, Option<String>, Option<String>), String> {
    let trimmed = uri.trim();
    let (prefix, authority, rest) = split_uri(trimmed)?;
    let Some((raw_userinfo, raw_hosts)) = authority.rsplit_once('@') else {
        return Ok((trimmed.to_string(), None, None));
    };
    if raw_hosts.is_empty() {
        return Err("MongoDB URI is missing a host".to_string());
    }
    let (raw_user, raw_password) = match raw_userinfo.split_once(':') {
        Some((user, password)) => (user, Some(password)),
        None => (raw_userinfo, None),
    };
    let user = percent_decode(raw_user)?;
    let password = match raw_password {
        Some(password) => Some(percent_decode(password)?),
        None => None,
    };
    let sanitized = format!("{prefix}{raw_hosts}{rest}");
    Ok((sanitized, Some(user), password))
}

/// Injects percent-encoded credentials into a MongoDB URI, replacing any existing userinfo.
///
/// The special characters `@`, `:`, `/`, `%`, `?`, `#`, `[`, `]` and other reserved or non-ASCII
/// bytes are percent-encoded so they cannot break the URI structure.
pub fn inject_userinfo(uri: &str, user: &str, password: Option<&str>) -> Result<String, String> {
    let (sanitized, _, _) = split_userinfo(uri)?;
    let (prefix, authority, rest) = split_uri(&sanitized)?;
    if user.is_empty() && password.is_none() {
        return Ok(sanitized);
    }
    let mut userinfo = percent_encode(user);
    if let Some(password) = password {
        userinfo.push(':');
        userinfo.push_str(&percent_encode(password));
    }
    Ok(format!("{prefix}{userinfo}@{authority}{rest}"))
}

/// Returns the host entries of a MongoDB URI in authority order.
///
/// Each entry is returned as written (`host`, `host:port`, `[ipv6]`, or `[ipv6]:port`). For
/// `mongodb+srv://` URIs exactly one host is allowed and no explicit port may be present.
pub fn hosts(uri: &str) -> Result<Vec<String>, String> {
    let trimmed = uri.trim();
    let (_, authority, _) = split_uri(trimmed)?;
    let host_list = authority
        .rsplit_once('@')
        .map(|(_, hosts)| hosts)
        .unwrap_or(authority);
    if host_list.is_empty() {
        return Err("MongoDB URI is missing a host".to_string());
    }
    let entries: Vec<&str> = host_list.split(',').collect();
    for entry in &entries {
        validate_host_entry(entry)?;
    }
    if is_srv_uri(trimmed) {
        if entries.len() != 1 {
            return Err("mongodb+srv:// URIs must contain exactly one host".to_string());
        }
        if host_entry_has_port(entries[0]) {
            return Err("mongodb+srv:// URIs must not specify a port".to_string());
        }
    }
    Ok(entries.into_iter().map(str::to_string).collect())
}

/// Returns the percent-decoded database path segment after `/`, when present.
pub fn database(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    let (_, _, rest) = split_uri(trimmed).ok()?;
    let after_slash = rest.strip_prefix('/')?;
    let end = after_slash
        .find(['/', '?', '#'])
        .unwrap_or(after_slash.len());
    let raw = &after_slash[..end];
    if raw.is_empty() {
        return None;
    }
    let decoded = percent_decode_lossy(raw);
    let trimmed = decoded.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Looks up a query parameter by name (case-insensitive) and returns its percent-decoded value.
pub fn query_param(uri: &str, key: &str) -> Option<String> {
    let trimmed = uri.trim();
    let scheme_end = trimmed.find("://")?;
    let after_scheme = &trimmed[scheme_end + 3..];
    let query_start = after_scheme.find('?')?;
    let query_and_fragment = &after_scheme[query_start + 1..];
    let query = query_and_fragment.split('#').next().unwrap_or("");
    let wanted = key.trim();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let decoded_key = percent_decode_lossy(raw_key);
        if decoded_key.eq_ignore_ascii_case(wanted) {
            return Some(percent_decode_lossy(raw_value));
        }
    }
    None
}

/// Appends a percent-encoded query parameter to `uri`.
pub fn append_query_param(uri: &str, key: &str, value: &str) -> String {
    let trimmed = uri.trim();
    let encoded = format!("{}={}", percent_encode(key), percent_encode(value));
    let Some(hash_index) = trimmed.find('#') else {
        let separator = if trimmed.ends_with('?') || trimmed.ends_with('&') {
            ""
        } else if trimmed.contains('?') {
            "&"
        } else {
            "?"
        };
        return format!("{trimmed}{separator}{encoded}");
    };
    let (before_fragment, fragment) = trimmed.split_at(hash_index);
    let separator = if before_fragment.ends_with('?') || before_fragment.ends_with('&') {
        ""
    } else if before_fragment.contains('?') {
        "&"
    } else {
        "?"
    };
    format!("{before_fragment}{separator}{encoded}{fragment}")
}

/// Splits a MongoDB URI into `(prefix_through_slashes, authority, rest)`.
fn split_uri(uri: &str) -> Result<(&str, &str, &str), String> {
    if !is_mongo_uri(uri) {
        return Err("not a MongoDB URI".to_string());
    }
    reject_unescaped_at(uri)?;
    let scheme_end = uri
        .find("://")
        .map(|position| position + 3)
        .ok_or_else(|| "not a MongoDB URI".to_string())?;
    let after_scheme = &uri[scheme_end..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() {
        return Err("MongoDB URI is missing a host".to_string());
    }
    Ok((
        &uri[..scheme_end],
        authority,
        &after_scheme[authority_end..],
    ))
}

/// Rejects raw `@` characters in the path or repeated inside the authority.
///
/// A URI like `mongodb://user:12/ab@host` has no authority userinfo according to
/// [`has_userinfo`], so an unescaped `@` in the path could otherwise be persisted as part of a
/// profile host string. Requiring percent-encoding keeps the authority unambiguous.
fn reject_unescaped_at(uri: &str) -> Result<(), String> {
    let Some(scheme_end) = uri.find("://").map(|position| position + 3) else {
        return Ok(());
    };
    let after_scheme = &uri[scheme_end..];
    let before_query_or_fragment = after_scheme
        .find(['?', '#'])
        .map(|end| &after_scheme[..end])
        .unwrap_or(after_scheme);
    if !before_query_or_fragment.contains('@') {
        return Ok(());
    }
    let authority_end = before_query_or_fragment
        .find('/')
        .unwrap_or(before_query_or_fragment.len());
    let authority = &before_query_or_fragment[..authority_end];
    let path = &before_query_or_fragment[authority_end..];
    if path.contains('@') || authority.matches('@').count() > 1 {
        return Err(
            "MongoDB URI contains an unescaped `@`; percent-encode special characters in \
             usernames and passwords (for example `@` as `%40`)"
                .to_string(),
        );
    }
    Ok(())
}

fn validate_host_entry(entry: &str) -> Result<(), String> {
    if entry.is_empty() {
        return Err("MongoDB URI contains an empty host".to_string());
    }
    if let Some(rest) = entry.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| "invalid IPv6 host in MongoDB URI".to_string())?;
        if host.is_empty() {
            return Err("invalid IPv6 host in MongoDB URI".to_string());
        }
        if after.is_empty() {
            return Ok(());
        }
        let Some(port) = after.strip_prefix(':') else {
            return Err("invalid host in MongoDB URI".to_string());
        };
        validate_port(port)
    } else {
        let colon_count = entry.matches(':').count();
        match colon_count {
            0 => Ok(()),
            1 => {
                let (host, port) = entry
                    .split_once(':')
                    .ok_or_else(|| "invalid host in MongoDB URI".to_string())?;
                if host.is_empty() {
                    return Err("MongoDB URI contains an empty host".to_string());
                }
                validate_port(port)
            }
            _ => Err("IPv6 hosts in MongoDB URI must be enclosed in brackets".to_string()),
        }
    }
}

fn validate_port(port: &str) -> Result<(), String> {
    if port.is_empty() {
        return Err("MongoDB URI has an empty port".to_string());
    }
    match port.parse::<u16>() {
        Ok(value) if value > 0 && port.bytes().all(|byte| byte.is_ascii_digit()) => Ok(()),
        _ => Err("MongoDB URI has an invalid port".to_string()),
    }
}

fn host_entry_has_port(entry: &str) -> bool {
    if let Some(rest) = entry.strip_prefix('[') {
        return rest
            .split_once(']')
            .is_some_and(|(_, after)| after.starts_with(':'));
    }
    entry.contains(':')
}

fn percent_decode(input: &str) -> Result<String, String> {
    let mut bytes = Vec::with_capacity(input.len());
    let raw = input.as_bytes();
    let mut index = 0;
    while index < raw.len() {
        if raw[index] == b'%'
            && index + 2 < raw.len()
            && let (Some(high), Some(low)) = (hex_value(raw[index + 1]), hex_value(raw[index + 2]))
        {
            bytes.push((high << 4) | low);
            index += 3;
            continue;
        }
        bytes.push(raw[index]);
        index += 1;
    }
    String::from_utf8(bytes)
        .map_err(|_| "MongoDB URI contains invalid percent-encoded UTF-8".to_string())
}

fn percent_decode_lossy(input: &str) -> String {
    percent_decode(input).unwrap_or_else(|_| input.to_string())
}

fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_mongo_and_srv_uris_case_insensitively() {
        assert!(is_mongo_uri("mongodb://localhost:27017"));
        assert!(is_mongo_uri("MONGODB://localhost"));
        assert!(is_mongo_uri("  mongodb+srv://cluster.example.net/app  "));
        assert!(is_mongo_uri("MongoDB+SRV://cluster.example.net"));
        assert!(!is_mongo_uri("postgresql://localhost"));
        assert!(!is_mongo_uri("localhost:27017"));
        assert!(!is_mongo_uri(""));

        assert!(is_srv_uri("mongodb+srv://cluster.example.net"));
        assert!(is_srv_uri("MONGODB+SRV://cluster.example.net"));
        assert!(!is_srv_uri("mongodb://localhost"));
    }

    #[test]
    fn userinfo_stripping_and_injection_roundtrip_special_characters() {
        let base = "mongodb://h1:27017,h2/app?replicaSet=rs0";
        let user = "admin@corp";
        let password = "p@ss:/%?#word";
        let injected = inject_userinfo(base, user, Some(password)).unwrap();
        assert!(injected.starts_with("mongodb://admin%40corp:p%40ss%3A%2F%25%3F%23word@h1:27017"));
        assert!(!injected.contains("p@ss"));
        assert!(has_userinfo(&injected));

        let (sanitized, parsed_user, parsed_password) = split_userinfo(&injected).unwrap();
        assert_eq!(sanitized, base);
        assert_eq!(parsed_user.as_deref(), Some(user));
        assert_eq!(parsed_password.as_deref(), Some(password));
    }

    #[test]
    fn split_and_inject_handle_password_only_and_no_userinfo() {
        let (sanitized, user, password) = split_userinfo("mongodb://h1/app").unwrap();
        assert_eq!(sanitized, "mongodb://h1/app");
        assert_eq!(user, None);
        assert_eq!(password, None);
        assert!(!has_userinfo("mongodb://h1/app"));

        let (sanitized, user, password) = split_userinfo("mongodb://:secret@h1/app").unwrap();
        assert_eq!(sanitized, "mongodb://h1/app");
        assert_eq!(user.as_deref(), Some(""));
        assert_eq!(password.as_deref(), Some("secret"));
        assert!(has_userinfo("mongodb://:secret@h1/app"));

        let injected = inject_userinfo("mongodb://h1/app", "user", None).unwrap();
        assert_eq!(injected, "mongodb://user@h1/app");
        assert_eq!(
            split_userinfo(&injected).unwrap(),
            (
                "mongodb://h1/app".to_string(),
                Some("user".to_string()),
                None
            )
        );
        assert_eq!(
            inject_userinfo("mongodb://h1/app", "", None).unwrap(),
            "mongodb://h1/app"
        );
    }

    #[test]
    fn rejects_unescaped_at_sign_after_authority() {
        let error = hosts("mongodb://user:12/ab@host").expect_err("raw @ in path must be rejected");
        assert!(error.contains("percent-encode"), "{error}");
        assert!(split_userinfo("mongodb://user:12/ab@host").is_err());
        assert!(hosts("mongodb://host/db@name").is_err());
        assert!(hosts("mongodb://user:p@ss@host/app").is_err());
        assert!(hosts("mongodb://host/app%40name").is_ok());
    }

    #[test]
    fn parses_multi_host_replica_sets_and_ipv6_hosts() {
        assert_eq!(
            hosts("mongodb://h1:27017,h2,db3.example.net:27018/app?replicaSet=rs0").unwrap(),
            vec![
                "h1:27017".to_string(),
                "h2".to_string(),
                "db3.example.net:27018".to_string()
            ]
        );
        assert_eq!(
            hosts("mongodb://[::1]:27017/app").unwrap(),
            vec!["[::1]:27017".to_string()]
        );
        assert_eq!(
            hosts("mongodb://[2001:db8::1]/app").unwrap(),
            vec!["[2001:db8::1]".to_string()]
        );
        assert!(hosts("mongodb://h1:not-a-port/app").is_err());
        assert!(hosts("mongodb://h1:0/app").is_err());
        assert!(hosts("mongodb://h1,,h2/app").is_err());
        assert!(hosts("mongodb:///app").is_err());
        assert!(hosts("mongodb://2001:db8::1/app").is_err());
    }

    #[test]
    fn validates_srv_single_host_without_port() {
        assert_eq!(
            hosts("mongodb+srv://cluster0.example.net/app?retryWrites=true").unwrap(),
            vec!["cluster0.example.net".to_string()]
        );
        assert!(hosts("mongodb+srv://h1,h2/app").is_err());
        assert!(hosts("mongodb+srv://h1:27017/app").is_err());
        assert!(hosts("mongodb+srv://[::1]:27017/app").is_err());
        assert!(hosts("mongodb+srv://[::1]/app").is_ok());
    }

    #[test]
    fn extracts_database_and_query_parameters() {
        assert_eq!(
            database("mongodb://h1:27017/analytics?retryWrites=true"),
            Some("analytics".to_string())
        );
        assert_eq!(database("mongodb://h1/"), None);
        assert_eq!(database("mongodb://h1"), None);
        assert_eq!(database("mongodb://h1/?x=1"), None);
        assert_eq!(database("mongodb://h1/my%20db"), Some("my db".to_string()));

        let uri = "mongodb://h1/app?authSource=admin&retryWrites=true";
        assert_eq!(query_param(uri, "authSource").as_deref(), Some("admin"));
        assert_eq!(query_param(uri, "authsource").as_deref(), Some("admin"));
        assert_eq!(query_param(uri, "RETRYWRITES").as_deref(), Some("true"));
        assert_eq!(query_param(uri, "missing"), None);
        assert_eq!(
            query_param("mongodb://h1/app?tlsCAFile=%2Fetc%2Fca.pem", "tlsCAFile"),
            Some("/etc/ca.pem".to_string())
        );

        assert_eq!(
            append_query_param("mongodb://h1/app", "authSource", "admin"),
            "mongodb://h1/app?authSource=admin"
        );
        assert_eq!(
            append_query_param("mongodb://h1/app?retryWrites=true", "authSource", "admin"),
            "mongodb://h1/app?retryWrites=true&authSource=admin"
        );
        assert_eq!(
            append_query_param("mongodb://h1/app#frag", "tls", "true"),
            "mongodb://h1/app?tls=true#frag"
        );
        assert_eq!(
            append_query_param("mongodb://h1/app", "appName", "my app"),
            "mongodb://h1/app?appName=my%20app"
        );
    }
}
