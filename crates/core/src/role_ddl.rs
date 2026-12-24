//! Pure PostgreSQL role DDL generation and validation.
//!
//! This module never touches the network. It validates a [`RoleChange`], produces the exact
//! ordered SQL statements needed to apply it, and reconstructs a role script from existing
//! [`RoleDetails`].

use std::collections::BTreeSet;

use crate::error::{CoreError, CoreResult};
use crate::sql_admin::{
    GrantTarget, Privilege, RoleAttributes, RoleChange, RoleDetails, RoleGrants,
};
use crate::sql_edit::pg_literal;
use crate::sql_util::quote_ident;

/// PostgreSQL server version assumed when creating a role (no existing version is available).
const CREATE_SERVER_VERSION: u32 = 170_000;

/// Password placeholder emitted when a script is rendered for display.
const REDACTED_PASSWORD: &str = "'********'";

/// How a `PASSWORD` value should be rendered in generated SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordSql<'a> {
    /// Render a redacted placeholder instead of the real password.
    Redacted,
    /// Render an already client-side encoded verifier/hash.
    Encoded(&'a str),
}

/// One validation failure for a role field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleFieldError {
    /// Name of the offending field (`name`, `comment`, `valid_until`, ...).
    pub field: &'static str,
    /// Human readable explanation.
    pub message: String,
}

impl RoleFieldError {
    fn new(field: &'static str, message: impl Into<String>) -> Self {
        Self {
            field,
            message: message.into(),
        }
    }
}

/// Validates a role creation or modification request.
pub fn validate_role_change(change: &RoleChange) -> Result<(), Vec<RoleFieldError>> {
    let mut errors = Vec::new();
    let desired = &change.desired;
    let original = change.original.as_ref();
    let name = desired.name.as_str();

    if name.trim().is_empty() {
        errors.push(RoleFieldError::new("name", "Role name must not be empty"));
    }
    if name.len() > 63 {
        errors.push(RoleFieldError::new(
            "name",
            "Role name must be at most 63 bytes",
        ));
    }
    if name.contains('\0') {
        errors.push(RoleFieldError::new(
            "name",
            "Role name must not contain NUL bytes",
        ));
    }

    let lower_name = name.to_ascii_lowercase();
    let creating_or_renaming = original.is_none_or(|details| details.role.name != name);
    if creating_or_renaming && lower_name.starts_with("pg_") {
        errors.push(RoleFieldError::new(
            "name",
            "Role names starting with pg_ are reserved for system roles",
        ));
    }
    if lower_name == "public" || lower_name == "none" {
        errors.push(RoleFieldError::new(
            "name",
            "public and none are reserved role names",
        ));
    }

    if let Some(comment) = &desired.comment
        && comment.contains('\0')
    {
        errors.push(RoleFieldError::new(
            "comment",
            "Role comment must not contain NUL bytes",
        ));
    }

    if let Some(raw) = &desired.attributes.valid_until {
        if raw.contains('\0') {
            errors.push(RoleFieldError::new(
                "valid_until",
                "Expiry timestamp must not contain NUL bytes",
            ));
        } else if normalize_valid_until(raw).is_none() {
            errors.push(RoleFieldError::new(
                "valid_until",
                "Expiry timestamp must use YYYY-MM-DD[ HH:MM[:SS]][offset] format",
            ));
        }
    }

    if let Some(password) = &change.password
        && password.expose().contains('\0')
    {
        errors.push(RoleFieldError::new(
            "password",
            "Password must not contain NUL bytes",
        ));
    }

    if desired.attributes.connection_limit < -1 {
        errors.push(RoleFieldError::new(
            "connection_limit",
            "Connection limit must be -1 (unlimited) or greater",
        ));
    }

    let server_version = original.map_or(CREATE_SERVER_VERSION, |details| details.server_version);
    for (target, privileges) in &desired.grants {
        let allowed = Privilege::allowed_for(target, server_version);
        for privilege in privileges {
            if !allowed.contains(privilege) {
                errors.push(RoleFieldError::new(
                    "grants",
                    format!(
                        "Privilege {} is not valid for {}",
                        privilege.as_sql(),
                        describe_target(target)
                    ),
                ));
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Normalizes a role expiry timestamp to `YYYY-MM-DD HH:MM:SS+00` in UTC.
///
/// Accepts `YYYY-MM-DD[ HH:MM[:SS]]` with an optional offset (`Z`, `+00`, `+03:00`, ...).
/// Returns `None` when the input is not a valid timestamp.
pub fn normalize_valid_until(raw: &str) -> Option<String> {
    let text = raw.trim();
    if !text.is_ascii() || text.len() < 10 {
        return None;
    }

    let year = parse_digits(text, 0, 4)?;
    if text.as_bytes().get(4) != Some(&b'-') {
        return None;
    }
    let month = parse_digits(text, 5, 2)?;
    if text.as_bytes().get(7) != Some(&b'-') {
        return None;
    }
    let day = parse_digits(text, 8, 2)?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }

    let mut hour = 0i64;
    let mut minute = 0i64;
    let mut second = 0i64;
    let mut offset_minutes = 0i64;
    let mut rest = &text[10..];

    if !rest.is_empty() {
        if rest.starts_with(' ') || rest.starts_with('T') || rest.starts_with('t') {
            rest = &rest[1..];
            if rest.starts_with(|character: char| character.is_ascii_digit()) {
                let parsed_hour = parse_digits(rest, 0, 2)?;
                if rest.as_bytes().get(2) != Some(&b':') {
                    return None;
                }
                let parsed_minute = parse_digits(rest, 3, 2)?;
                if parsed_hour > 23 || parsed_minute > 59 {
                    return None;
                }
                hour = parsed_hour;
                minute = parsed_minute;
                rest = &rest[5..];
                if rest.starts_with(':') {
                    let parsed_second = parse_digits(rest, 1, 2)?;
                    if parsed_second > 59 {
                        return None;
                    }
                    second = parsed_second;
                    rest = &rest[3..];
                }
            }
        }

        rest = rest.trim_start_matches(' ');
        if !rest.is_empty() {
            let first = rest.as_bytes()[0];
            match first {
                b'+' | b'-' => {
                    let sign = if first == b'+' { 1i64 } else { -1i64 };
                    let (offset_hour, offset_minute) = parse_offset(&rest[1..])?;
                    if offset_hour > 23 || offset_minute > 59 {
                        return None;
                    }
                    offset_minutes = sign * (offset_hour * 60 + offset_minute);
                }
                b'Z' | b'z' => {
                    if rest.len() != 1 {
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }

    let local_minutes = days_from_civil(year, month, day) * 1440 + hour * 60 + minute;
    let utc_minutes = local_minutes - offset_minutes;
    let days = utc_minutes.div_euclid(1440);
    let minute_of_day = utc_minutes.rem_euclid(1440);
    let (utc_year, utc_month, utc_day) = civil_from_days(days);
    let utc_hour = minute_of_day / 60;
    let utc_minute = minute_of_day % 60;
    Some(format!(
        "{utc_year:04}-{utc_month:02}-{utc_day:02} {utc_hour:02}:{utc_minute:02}:{second:02}+00"
    ))
}

/// Generates the ordered SQL statements that apply `change`.
///
/// A no-op change (no attribute, comment, grant or rename difference and no password) returns an
/// empty vector.
pub fn role_change_sql(change: &RoleChange, password: PasswordSql<'_>) -> CoreResult<Vec<String>> {
    validate_role_change(change).map_err(|errors| {
        CoreError::Query(format!("invalid role change: {}", format_errors(&errors)))
    })?;

    let mut statements = Vec::new();
    let original = change.original.as_ref();
    let new_name = change.desired.name.as_str();
    let quoted_new = quote_ident(new_name);

    if let Some(original) = original {
        let old_name = original.role.name.as_str();
        if old_name != new_name {
            statements.push(format!(
                "ALTER ROLE {} RENAME TO {quoted_new}",
                quote_ident(old_name)
            ));
        }
    }

    match original {
        None => {
            let clauses = create_attribute_clauses(&change.desired.attributes)?;
            if clauses.is_empty() {
                statements.push(format!("CREATE ROLE {quoted_new}"));
            } else {
                statements.push(format!(
                    "CREATE ROLE {quoted_new} WITH {}",
                    clauses.join(" ")
                ));
            }
        }
        Some(original) => {
            let clauses =
                alter_attribute_clauses(&original.role.attributes, &change.desired.attributes)?;
            if !clauses.is_empty() {
                statements.push(format!(
                    "ALTER ROLE {quoted_new} WITH {}",
                    clauses.join(" ")
                ));
            }
        }
    }

    if let Some(new_password) = &change.password
        && !new_password.is_empty()
    {
        let token = match password {
            PasswordSql::Redacted => REDACTED_PASSWORD.to_string(),
            PasswordSql::Encoded(encoded) => pg_literal(encoded),
        };
        statements.push(format!("ALTER ROLE {quoted_new} PASSWORD {token}"));
    }

    let comment_changed = match original {
        None => change.desired.comment.is_some(),
        Some(original) => original.role.comment != change.desired.comment,
    };
    if comment_changed {
        match &change.desired.comment {
            Some(comment) => statements.push(format!(
                "COMMENT ON ROLE {quoted_new} IS {}",
                pg_literal(comment)
            )),
            None => statements.push(format!("COMMENT ON ROLE {quoted_new} IS NULL")),
        }
    }

    let empty_grants = RoleGrants::new();
    let existing_grants = original.map_or(&empty_grants, |details| &details.grants);

    let mut targets: BTreeSet<&GrantTarget> = BTreeSet::new();
    targets.extend(existing_grants.keys());
    targets.extend(change.desired.grants.keys());

    let mut revokes: Vec<(&GrantTarget, Vec<Privilege>)> = Vec::new();
    let mut grants: Vec<(&GrantTarget, Vec<Privilege>)> = Vec::new();
    for target in targets {
        let existing = existing_grants.get(target);
        let desired = change.desired.grants.get(target);

        if let Some(existing) = existing {
            let mut revoked = Vec::new();
            for (privilege, current) in existing {
                let wanted = desired.is_some_and(|set| set.contains(privilege));
                if !wanted && current.locked_by.is_none() && !current.via_ownership {
                    revoked.push(*privilege);
                }
            }
            if !revoked.is_empty() {
                revokes.push((target, revoked));
            }
        }

        if let Some(desired) = desired {
            let mut added = Vec::new();
            for privilege in desired {
                let already_exists = existing.is_some_and(|map| map.contains_key(privilege));
                if !already_exists {
                    added.push(*privilege);
                }
            }
            if !added.is_empty() {
                grants.push((target, added));
            }
        }
    }

    for (target, privileges) in revokes {
        statements.push(format!(
            "REVOKE {} ON {} FROM {quoted_new}",
            render_privileges(&privileges),
            render_target(target)
        ));
    }
    for (target, privileges) in grants {
        statements.push(format!(
            "GRANT {} ON {} TO {quoted_new}",
            render_privileges(&privileges),
            render_target(target)
        ));
    }

    Ok(statements)
}

/// Reconstructs a full role script from existing role details.
pub fn role_script(details: &RoleDetails) -> CoreResult<String> {
    let role = &details.role;
    if role.name.contains('\0') {
        return Err(CoreError::Query(
            "Role name must not contain NUL bytes".to_string(),
        ));
    }
    let quoted = quote_ident(&role.name);
    let mut statements = Vec::new();
    let clauses = create_attribute_clauses(&role.attributes)?;
    if clauses.is_empty() {
        statements.push(format!("CREATE ROLE {quoted}"));
    } else {
        statements.push(format!("CREATE ROLE {quoted} WITH {}", clauses.join(" ")));
    }

    if let Some(comment) = &role.comment {
        if comment.contains('\0') {
            return Err(CoreError::Query(
                "Role comment must not contain NUL bytes".to_string(),
            ));
        }
        statements.push(format!(
            "COMMENT ON ROLE {quoted} IS {}",
            pg_literal(comment)
        ));
    }

    for parent in &details.member_of {
        if parent.contains('\0') {
            return Err(CoreError::Query(
                "Role membership name must not contain NUL bytes".to_string(),
            ));
        }
        statements.push(format!("GRANT {} TO {quoted}", quote_ident(parent)));
    }

    for (target, privileges) in &details.grants {
        let mut plain = Vec::new();
        let mut grantable = Vec::new();
        for (privilege, current) in privileges {
            if current.via_ownership || current.locked_by.is_some() {
                continue;
            }
            if current.grantable {
                grantable.push(*privilege);
            } else {
                plain.push(*privilege);
            }
        }
        if !plain.is_empty() {
            statements.push(format!(
                "GRANT {} ON {} TO {quoted}",
                render_privileges(&plain),
                render_target(target)
            ));
        }
        if !grantable.is_empty() {
            statements.push(format!(
                "GRANT {} ON {} TO {quoted} WITH GRANT OPTION",
                render_privileges(&grantable),
                render_target(target)
            ));
        }
    }

    Ok(statements
        .into_iter()
        .map(|statement| format!("{statement};"))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn create_attribute_clauses(attributes: &RoleAttributes) -> CoreResult<Vec<String>> {
    let defaults = RoleAttributes::default();
    let mut clauses = Vec::new();
    if attributes.can_login != defaults.can_login {
        clauses.push(
            if attributes.can_login {
                "LOGIN"
            } else {
                "NOLOGIN"
            }
            .to_string(),
        );
    }
    if attributes.superuser != defaults.superuser {
        clauses.push(
            if attributes.superuser {
                "SUPERUSER"
            } else {
                "NOSUPERUSER"
            }
            .to_string(),
        );
    }
    if attributes.create_db != defaults.create_db {
        clauses.push(
            if attributes.create_db {
                "CREATEDB"
            } else {
                "NOCREATEDB"
            }
            .to_string(),
        );
    }
    if attributes.create_role != defaults.create_role {
        clauses.push(
            if attributes.create_role {
                "CREATEROLE"
            } else {
                "NOCREATEROLE"
            }
            .to_string(),
        );
    }
    if attributes.inherit != defaults.inherit {
        clauses.push(
            if attributes.inherit {
                "INHERIT"
            } else {
                "NOINHERIT"
            }
            .to_string(),
        );
    }
    if attributes.replication != defaults.replication {
        clauses.push(
            if attributes.replication {
                "REPLICATION"
            } else {
                "NOREPLICATION"
            }
            .to_string(),
        );
    }
    if attributes.bypass_rls != defaults.bypass_rls {
        clauses.push(
            if attributes.bypass_rls {
                "BYPASSRLS"
            } else {
                "NOBYPASSRLS"
            }
            .to_string(),
        );
    }
    if attributes.connection_limit != defaults.connection_limit {
        clauses.push(format!("CONNECTION LIMIT {}", attributes.connection_limit));
    }
    if let Some(raw) = &attributes.valid_until {
        let normalized = normalize_valid_until(raw)
            .ok_or_else(|| CoreError::Query(format!("Invalid valid_until timestamp: {raw}")))?;
        clauses.push(format!("VALID UNTIL {}", pg_literal(&normalized)));
    }
    Ok(clauses)
}

fn alter_attribute_clauses(
    original: &RoleAttributes,
    desired: &RoleAttributes,
) -> CoreResult<Vec<String>> {
    let mut clauses = Vec::new();
    if desired.can_login != original.can_login {
        clauses.push(
            if desired.can_login {
                "LOGIN"
            } else {
                "NOLOGIN"
            }
            .to_string(),
        );
    }
    if desired.superuser != original.superuser {
        clauses.push(
            if desired.superuser {
                "SUPERUSER"
            } else {
                "NOSUPERUSER"
            }
            .to_string(),
        );
    }
    if desired.create_db != original.create_db {
        clauses.push(
            if desired.create_db {
                "CREATEDB"
            } else {
                "NOCREATEDB"
            }
            .to_string(),
        );
    }
    if desired.create_role != original.create_role {
        clauses.push(
            if desired.create_role {
                "CREATEROLE"
            } else {
                "NOCREATEROLE"
            }
            .to_string(),
        );
    }
    if desired.inherit != original.inherit {
        clauses.push(
            if desired.inherit {
                "INHERIT"
            } else {
                "NOINHERIT"
            }
            .to_string(),
        );
    }
    if desired.replication != original.replication {
        clauses.push(
            if desired.replication {
                "REPLICATION"
            } else {
                "NOREPLICATION"
            }
            .to_string(),
        );
    }
    if desired.bypass_rls != original.bypass_rls {
        clauses.push(
            if desired.bypass_rls {
                "BYPASSRLS"
            } else {
                "NOBYPASSRLS"
            }
            .to_string(),
        );
    }
    if desired.connection_limit != original.connection_limit {
        clauses.push(format!("CONNECTION LIMIT {}", desired.connection_limit));
    }

    let original_valid = original
        .valid_until
        .as_deref()
        .map(|raw| normalize_valid_until(raw).unwrap_or_else(|| raw.to_string()));
    let desired_valid = desired
        .valid_until
        .as_deref()
        .map(|raw| normalize_valid_until(raw).unwrap_or_else(|| raw.to_string()));
    if desired_valid != original_valid {
        match desired_valid {
            Some(normalized) => clauses.push(format!("VALID UNTIL {}", pg_literal(&normalized))),
            None => clauses.push(format!("VALID UNTIL {}", pg_literal("infinity"))),
        }
    }

    Ok(clauses)
}

fn render_target(target: &GrantTarget) -> String {
    match target {
        GrantTarget::Database(name) => format!("DATABASE {}", quote_ident(name)),
        GrantTarget::Schema(name) => format!("SCHEMA {}", quote_ident(name)),
        GrantTarget::Table { schema, name } => {
            format!("TABLE {}.{}", quote_ident(schema), quote_ident(name))
        }
        GrantTarget::Sequence { schema, name } => {
            format!("SEQUENCE {}.{}", quote_ident(schema), quote_ident(name))
        }
    }
}

fn render_privileges(privileges: &[Privilege]) -> String {
    privileges
        .iter()
        .map(|privilege| privilege.as_sql())
        .collect::<Vec<_>>()
        .join(", ")
}

fn describe_target(target: &GrantTarget) -> String {
    match target {
        GrantTarget::Database(name) => format!("DATABASE {name}"),
        GrantTarget::Schema(name) => format!("SCHEMA {name}"),
        GrantTarget::Table { schema, name } => format!("TABLE {schema}.{name}"),
        GrantTarget::Sequence { schema, name } => format!("SEQUENCE {schema}.{name}"),
    }
}

fn format_errors(errors: &[RoleFieldError]) -> String {
    errors
        .iter()
        .map(|error| format!("{}: {}", error.field, error.message))
        .collect::<Vec<_>>()
        .join("; ")
}

fn parse_digits(text: &str, start: usize, length: usize) -> Option<i64> {
    let end = start.checked_add(length)?;
    let slice = text.get(start..end)?;
    if slice.len() == length && slice.bytes().all(|byte| byte.is_ascii_digit()) {
        slice.parse().ok()
    } else {
        None
    }
}

fn parse_offset(body: &str) -> Option<(i64, i64)> {
    if body.len() == 2 {
        Some((parse_digits(body, 0, 2)?, 0))
    } else if body.len() == 5 && body.as_bytes().get(2) == Some(&b':') {
        Some((parse_digits(body, 0, 2)?, parse_digits(body, 3, 2)?))
    } else if body.len() == 4 && body.bytes().all(|byte| byte.is_ascii_digit()) {
        Some((parse_digits(body, 0, 2)?, parse_digits(body, 2, 2)?))
    } else {
        None
    }
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Proleptic Gregorian date for days since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::sql_admin::{ExistingPrivilege, RoleInfo, RoleSpec, SecretText};

    fn role(name: &str, attributes: RoleAttributes, comment: Option<&str>) -> RoleInfo {
        RoleInfo {
            name: name.to_string(),
            comment: comment.map(str::to_string),
            attributes,
            is_system: name.to_ascii_lowercase().starts_with("pg_"),
        }
    }

    fn details(
        name: &str,
        attributes: RoleAttributes,
        comment: Option<&str>,
        grants: RoleGrants,
    ) -> RoleDetails {
        RoleDetails {
            role: role(name, attributes, comment),
            member_of: Vec::new(),
            grants,
            server_version: 160_000,
            is_current_user: false,
        }
    }

    fn spec(name: &str) -> RoleSpec {
        RoleSpec {
            name: name.to_string(),
            comment: None,
            attributes: RoleAttributes::default(),
            grants: BTreeMap::new(),
        }
    }

    fn change(original: Option<RoleDetails>, desired: RoleSpec) -> RoleChange {
        RoleChange {
            original,
            desired,
            password: None,
        }
    }

    fn existing(
        grantable: bool,
        locked_by: Option<&str>,
        via_ownership: bool,
    ) -> ExistingPrivilege {
        ExistingPrivilege {
            grantable,
            locked_by: locked_by.map(str::to_string),
            via_ownership,
        }
    }

    fn table_target() -> GrantTarget {
        GrantTarget::Table {
            schema: "public".to_string(),
            name: "orders".to_string(),
        }
    }

    fn generate(change: &RoleChange) -> Vec<String> {
        role_change_sql(change, PasswordSql::Redacted).expect("SQL generation")
    }

    #[test]
    fn noop_change_produces_no_statements() {
        let mut grants = RoleGrants::new();
        let mut privileges = BTreeMap::new();
        privileges.insert(Privilege::Select, existing(false, None, false));
        grants.insert(table_target(), privileges);
        let attrs = RoleAttributes {
            can_login: true,
            connection_limit: 10,
            valid_until: Some("2030-01-01 00:00:00".to_string()),
            ..RoleAttributes::default()
        };
        let original = details("app", attrs.clone(), Some("hi"), grants.clone());
        let mut desired_grants = BTreeMap::new();
        desired_grants.insert(table_target(), BTreeSet::from([Privilege::Select]));
        let desired = RoleSpec {
            name: "app".to_string(),
            comment: Some("hi".to_string()),
            attributes: RoleAttributes {
                valid_until: Some("2030-01-01".to_string()),
                ..attrs
            },
            grants: desired_grants,
        };
        assert!(generate(&change(Some(original), desired)).is_empty());
    }

    #[test]
    fn single_attribute_changes_only_emit_changed_attribute() {
        let original = details(
            "app",
            RoleAttributes {
                can_login: true,
                ..RoleAttributes::default()
            },
            None,
            RoleGrants::new(),
        );
        let mut desired = spec("app");
        desired.attributes.can_login = true;
        desired.attributes.create_db = true;
        assert_eq!(
            generate(&change(Some(original), desired)),
            vec!["ALTER ROLE \"app\" WITH CREATEDB"]
        );
    }

    #[test]
    fn alter_emits_negative_and_connection_limit_clauses() {
        let original = details(
            "app",
            RoleAttributes {
                can_login: true,
                superuser: true,
                inherit: false,
                connection_limit: 5,
                ..RoleAttributes::default()
            },
            None,
            RoleGrants::new(),
        );
        let mut desired = spec("app");
        desired.attributes.can_login = false;
        desired.attributes.superuser = false;
        desired.attributes.inherit = true;
        desired.attributes.connection_limit = -1;
        assert_eq!(
            generate(&change(Some(original), desired)),
            vec!["ALTER ROLE \"app\" WITH NOLOGIN NOSUPERUSER INHERIT CONNECTION LIMIT -1"]
        );
    }

    #[test]
    fn rename_is_first_and_rest_uses_new_name() {
        let original = details(
            "old_name",
            RoleAttributes::default(),
            Some("old"),
            RoleGrants::new(),
        );
        let mut desired = spec("new_name");
        desired.attributes.can_login = true;
        desired.comment = None;
        let mut grants = BTreeMap::new();
        grants.insert(
            table_target(),
            BTreeSet::from([Privilege::Select, Privilege::Insert]),
        );
        desired.grants = grants;
        assert_eq!(
            generate(&change(Some(original), desired)),
            vec![
                "ALTER ROLE \"old_name\" RENAME TO \"new_name\"",
                "ALTER ROLE \"new_name\" WITH LOGIN",
                "COMMENT ON ROLE \"new_name\" IS NULL",
                "GRANT SELECT, INSERT ON TABLE \"public\".\"orders\" TO \"new_name\"",
            ]
        );
    }

    #[test]
    fn create_emits_non_default_attributes_only() {
        let mut desired = spec("fresh");
        assert_eq!(
            generate(&change(None, desired.clone())),
            vec!["CREATE ROLE \"fresh\""]
        );

        desired.attributes.can_login = true;
        desired.attributes.connection_limit = 12;
        desired.attributes.valid_until = Some("2030-01-02 03:04:05+03:00".to_string());
        desired.comment = Some("Created".to_string());
        desired.grants.insert(
            table_target(),
            BTreeSet::from([Privilege::Select, Privilege::Update]),
        );
        assert_eq!(
            generate(&change(None, desired)),
            vec![
                "CREATE ROLE \"fresh\" WITH LOGIN CONNECTION LIMIT 12 VALID UNTIL \
                 '2030-01-02 00:04:05+00'",
                "COMMENT ON ROLE \"fresh\" IS 'Created'",
                "GRANT SELECT, UPDATE ON TABLE \"public\".\"orders\" TO \"fresh\"",
            ]
        );
    }

    #[test]
    fn clearing_valid_until_emits_infinity() {
        let original = details(
            "app",
            RoleAttributes {
                valid_until: Some("2030-01-01 00:00:00".to_string()),
                ..RoleAttributes::default()
            },
            None,
            RoleGrants::new(),
        );
        let desired = spec("app");
        assert_eq!(
            generate(&change(Some(original), desired)),
            vec!["ALTER ROLE \"app\" WITH VALID UNTIL 'infinity'"]
        );
    }

    #[test]
    fn valid_until_formats_are_normalized_to_utc() {
        assert_eq!(
            normalize_valid_until("2030-01-02").as_deref(),
            Some("2030-01-02 00:00:00+00")
        );
        assert_eq!(
            normalize_valid_until("2030-01-02 03:04").as_deref(),
            Some("2030-01-02 03:04:00+00")
        );
        assert_eq!(
            normalize_valid_until("2030-01-02 03:04:05+00").as_deref(),
            Some("2030-01-02 03:04:05+00")
        );
        assert_eq!(
            normalize_valid_until("2030-01-02 03:04:05Z").as_deref(),
            Some("2030-01-02 03:04:05+00")
        );
        assert_eq!(
            normalize_valid_until("2030-01-02 03:04:05+03:00").as_deref(),
            Some("2030-01-02 00:04:05+00")
        );
        // Crossing a day boundary backwards.
        assert_eq!(
            normalize_valid_until("2030-01-01 01:00:00+03").as_deref(),
            Some("2029-12-31 22:00:00+00")
        );
        // Crossing a day boundary forwards.
        assert_eq!(
            normalize_valid_until("2030-12-31 23:00:00-03:00").as_deref(),
            Some("2031-01-01 02:00:00+00")
        );
        for invalid in [
            "",
            "2030-1-1",
            "2030-13-01",
            "2030-02-30",
            "2030-01-02 24:00",
            "2030-01-02 12:60",
            "2030-01-02 12:00:60",
            "2030-01-02 12:00:00+99",
            "2030-01-02 12:00:00+03:60",
            "not-a-date",
            "2030-01-02 12:00:00 extra",
        ] {
            assert!(
                normalize_valid_until(invalid).is_none(),
                "{invalid:?} must be rejected"
            );
        }
    }

    #[test]
    fn password_redacted_and_encoded_differ_only_in_password_token() {
        let mut desired = spec("app");
        desired.attributes.can_login = true;
        let mut base = change(None, desired);
        base.password = Some(SecretText::new("hunter2"));
        let redacted = role_change_sql(&base, PasswordSql::Redacted).unwrap();
        let encoded =
            role_change_sql(&base, PasswordSql::Encoded("SCRAM-SHA-256$4096$abc$def")).unwrap();
        assert_eq!(redacted.len(), encoded.len());
        for (left, right) in redacted.iter().zip(&encoded) {
            if left.contains("PASSWORD") {
                assert_eq!(left, "ALTER ROLE \"app\" PASSWORD '********'");
                assert_eq!(
                    right,
                    "ALTER ROLE \"app\" PASSWORD 'SCRAM-SHA-256$4096$abc$def'"
                );
            } else {
                assert_eq!(left, right);
            }
        }
    }

    #[test]
    fn empty_password_is_skipped() {
        let mut base = change(None, spec("app"));
        base.password = Some(SecretText::new(""));
        assert_eq!(generate(&base), vec!["CREATE ROLE \"app\""]);
    }

    #[test]
    fn comments_handle_null_and_quoting() {
        let original = details(
            "app",
            RoleAttributes::default(),
            Some("old"),
            RoleGrants::new(),
        );
        let mut desired = spec("app");
        desired.comment = Some("it's a \"quoted\" \\ role".to_string());
        assert_eq!(
            generate(&change(Some(original), desired)),
            vec!["COMMENT ON ROLE \"app\" IS E'it''s a \"quoted\" \\\\ role'"]
        );
    }

    #[test]
    fn identifiers_and_literals_are_quoted_safely() {
        let mut desired = spec("we\"ird 'name' \\ ü");
        desired.attributes.can_login = true;
        desired.comment = Some("line\nnext ' quote \\ back".to_string());
        let grants = BTreeMap::from([(
            GrantTarget::Table {
                schema: "sch\"ema".to_string(),
                name: "täble'x".to_string(),
            },
            BTreeSet::from([Privilege::Select]),
        )]);
        desired.grants = grants;
        let sql = generate(&change(None, desired));
        assert_eq!(sql[0], "CREATE ROLE \"we\"\"ird 'name' \\ ü\" WITH LOGIN");
        assert_eq!(
            sql[1],
            "COMMENT ON ROLE \"we\"\"ird 'name' \\ ü\" IS E'line\nnext '' quote \\\\ back'"
        );
        assert_eq!(
            sql[2],
            "GRANT SELECT ON TABLE \"sch\"\"ema\".\"täble'x\" TO \"we\"\"ird 'name' \\ ü\""
        );
    }

    #[test]
    fn grant_diff_adds_removes_and_ignores_locked_or_owned_privileges() {
        let target = table_target();
        let mut original_grants = RoleGrants::new();
        original_grants.insert(
            target.clone(),
            BTreeMap::from([
                (Privilege::Select, existing(false, None, false)),
                (Privilege::Insert, existing(false, None, false)),
                (Privilege::Update, existing(true, None, false)),
                (Privilege::Delete, existing(false, Some("readonly"), false)),
                (Privilege::References, existing(true, None, true)),
            ]),
        );
        let original = details("app", RoleAttributes::default(), None, original_grants);
        let mut desired = spec("app");
        desired.grants.insert(
            target.clone(),
            BTreeSet::from([Privilege::Select, Privilege::Update, Privilege::Truncate]),
        );
        assert_eq!(
            generate(&change(Some(original), desired)),
            vec![
                "REVOKE INSERT ON TABLE \"public\".\"orders\" FROM \"app\"",
                "GRANT TRUNCATE ON TABLE \"public\".\"orders\" TO \"app\"",
            ]
        );
    }

    #[test]
    fn removing_whole_grant_target_row_revokes_all_revocable_privileges() {
        let target = table_target();
        let grants = RoleGrants::from([(
            target.clone(),
            BTreeMap::from([
                (Privilege::Delete, existing(false, None, false)),
                (Privilege::Select, existing(false, None, false)),
            ]),
        )]);
        let original = details("app", RoleAttributes::default(), None, grants);
        let desired = spec("app");
        assert_eq!(
            generate(&change(Some(original), desired)),
            vec!["REVOKE SELECT, DELETE ON TABLE \"public\".\"orders\" FROM \"app\""]
        );
    }

    #[test]
    fn grants_and_revokes_are_ordered_deterministically_across_targets() {
        let table = GrantTarget::Table {
            schema: "public".to_string(),
            name: "b".to_string(),
        };
        let sequence = GrantTarget::Sequence {
            schema: "public".to_string(),
            name: "a".to_string(),
        };
        let database = GrantTarget::Database("app".to_string());
        let schema = GrantTarget::Schema("public".to_string());
        let original_grants = RoleGrants::from([
            (
                table.clone(),
                BTreeMap::from([(Privilege::Update, existing(false, None, false))]),
            ),
            (
                sequence.clone(),
                BTreeMap::from([(Privilege::Select, existing(false, None, false))]),
            ),
        ]);
        let original = details("app", RoleAttributes::default(), None, original_grants);
        let mut desired = spec("app");
        desired.grants.insert(
            schema.clone(),
            BTreeSet::from([Privilege::Usage, Privilege::Create]),
        );
        desired.grants.insert(
            database.clone(),
            BTreeSet::from([Privilege::Connect, Privilege::Temporary]),
        );
        desired
            .grants
            .insert(sequence.clone(), BTreeSet::from([Privilege::Usage]));
        // table stays with Update and adds Select
        desired.grants.insert(
            table.clone(),
            BTreeSet::from([Privilege::Update, Privilege::Select]),
        );
        let sql = generate(&change(Some(original), desired));
        let revokes: Vec<&str> = sql
            .iter()
            .filter(|s| s.starts_with("REVOKE"))
            .map(String::as_str)
            .collect();
        let grants: Vec<&str> = sql
            .iter()
            .filter(|s| s.starts_with("GRANT"))
            .map(String::as_str)
            .collect();
        assert_eq!(
            revokes,
            vec!["REVOKE SELECT ON SEQUENCE \"public\".\"a\" FROM \"app\""]
        );
        assert_eq!(
            grants,
            vec![
                "GRANT CONNECT, TEMPORARY ON DATABASE \"app\" TO \"app\"",
                "GRANT USAGE, CREATE ON SCHEMA \"public\" TO \"app\"",
                "GRANT SELECT ON TABLE \"public\".\"b\" TO \"app\"",
                "GRANT USAGE ON SEQUENCE \"public\".\"a\" TO \"app\"",
            ]
        );
        // Revokes precede grants.
        let first_grant = sql.iter().position(|s| s.starts_with("GRANT")).unwrap();
        let last_revoke = sql.iter().rposition(|s| s.starts_with("REVOKE")).unwrap();
        assert!(last_revoke < first_grant);
    }

    #[test]
    fn no_cascade_or_grant_option_is_emitted_for_changes() {
        let mut desired = spec("app");
        desired.grants.insert(
            table_target(),
            BTreeSet::from([Privilege::Select, Privilege::Insert]),
        );
        let sql = generate(&change(None, desired));
        for statement in &sql {
            assert!(!statement.contains("CASCADE"));
            assert!(!statement.contains("WITH GRANT OPTION"));
        }
    }

    #[test]
    fn validates_name_rules() {
        let cases: Vec<(RoleChange, &str)> = vec![
            (change(None, spec("")), "empty"),
            (change(None, spec("   ")), "whitespace"),
            (change(None, spec(&"a".repeat(64))), "too long"),
            (change(None, spec("bad\0name")), "nul"),
            (change(None, spec("pg_new")), "pg_ create"),
            (change(None, spec("PG_New")), "pg_ create case"),
            (change(None, spec("public")), "public"),
            (change(None, spec("PuBlIc")), "public case"),
            (change(None, spec("none")), "none"),
            (
                change(
                    Some(details(
                        "old",
                        RoleAttributes::default(),
                        None,
                        RoleGrants::new(),
                    )),
                    spec("pg_renamed"),
                ),
                "pg_ rename",
            ),
        ];
        for (change, label) in cases {
            let errors = validate_role_change(&change).expect_err(label);
            assert!(
                errors.iter().any(|error| error.field == "name"),
                "{label}: {errors:?}"
            );
        }

        // Renaming an existing role without a pg_ target is allowed.
        let mut rename = change(
            Some(details(
                "pg_existing",
                RoleAttributes::default(),
                None,
                RoleGrants::new(),
            )),
            spec("pg_existing"),
        );
        rename.original.as_mut().unwrap().role.is_system = true;
        assert!(validate_role_change(&rename).is_ok());

        // NUL and comment checks.
        let mut with_comment = change(None, spec("ok"));
        with_comment.desired.comment = Some("bad\0comment".to_string());
        let errors = validate_role_change(&with_comment).unwrap_err();
        assert!(errors.iter().any(|error| error.field == "comment"));

        let mut with_password = change(None, spec("ok"));
        with_password.password = Some(SecretText::new("bad\0password"));
        let errors = validate_role_change(&with_password).unwrap_err();
        assert!(errors.iter().any(|error| error.field == "password"));
    }

    #[test]
    fn validates_valid_until_connection_limit_and_grant_targets() {
        let mut expired = change(None, spec("app"));
        expired.desired.attributes.valid_until = Some("2030-99-01".to_string());
        let errors = validate_role_change(&expired).unwrap_err();
        assert!(errors.iter().any(|error| error.field == "valid_until"));

        let mut nul_until = change(None, spec("app"));
        nul_until.desired.attributes.valid_until = Some("2030-01-01\0".to_string());
        let errors = validate_role_change(&nul_until).unwrap_err();
        assert!(errors.iter().any(|error| error.field == "valid_until"));

        let mut limit = change(None, spec("app"));
        limit.desired.attributes.connection_limit = -2;
        let errors = validate_role_change(&limit).unwrap_err();
        assert!(errors.iter().any(|error| error.field == "connection_limit"));

        // Select is invalid on a schema.
        let mut schema_select = change(None, spec("app"));
        schema_select.desired.grants.insert(
            GrantTarget::Schema("public".to_string()),
            BTreeSet::from([Privilege::Select]),
        );
        let errors = validate_role_change(&schema_select).unwrap_err();
        assert!(errors.iter().any(|error| error.field == "grants"));

        // Maintain is only valid on tables and only on PostgreSQL 17+.
        let mut maintain = change(None, spec("app"));
        maintain
            .desired
            .grants
            .insert(table_target(), BTreeSet::from([Privilege::Maintain]));
        assert!(validate_role_change(&maintain).is_ok());

        let original = details("app", RoleAttributes::default(), None, RoleGrants::new());
        let mut maintain_pg16 = change(Some(original.clone()), spec("app"));
        maintain_pg16
            .desired
            .grants
            .insert(table_target(), BTreeSet::from([Privilege::Maintain]));
        let errors = validate_role_change(&maintain_pg16).unwrap_err();
        assert!(errors.iter().any(|error| error.field == "grants"));

        let mut pg17 = original;
        pg17.server_version = 170_000;
        let mut maintain_pg17 = change(Some(pg17), spec("app"));
        maintain_pg17
            .desired
            .grants
            .insert(table_target(), BTreeSet::from([Privilege::Maintain]));
        assert!(validate_role_change(&maintain_pg17).is_ok());

        // Sequence does not accept DELETE even on PG17.
        let mut sequence_delete = change(None, spec("app"));
        sequence_delete.desired.grants.insert(
            GrantTarget::Sequence {
                schema: "public".to_string(),
                name: "seq".to_string(),
            },
            BTreeSet::from([Privilege::Delete]),
        );
        assert!(validate_role_change(&sequence_delete).is_err());
    }

    #[test]
    fn debug_format_never_contains_password() {
        let mut change = change(None, spec("app"));
        change.password = Some(SecretText::new("super-secret-password"));
        let debug = format!("{change:?}");
        assert!(!debug.contains("super-secret-password"));
        assert!(debug.contains("SecretText(***)"));
    }

    #[test]
    fn role_script_reconstructs_create_comment_and_grants() {
        let mut grants = RoleGrants::new();
        grants.insert(
            table_target(),
            BTreeMap::from([
                (Privilege::Select, existing(false, None, false)),
                (Privilege::Insert, existing(true, None, false)),
                (Privilege::References, existing(true, None, true)),
            ]),
        );
        grants.insert(
            GrantTarget::Database("app".to_string()),
            BTreeMap::from([
                (Privilege::Connect, existing(false, None, false)),
                (Privilege::Temporary, existing(false, Some("PUBLIC"), false)),
            ]),
        );
        let details = RoleDetails {
            role: role(
                "app",
                RoleAttributes {
                    can_login: true,
                    valid_until: Some("2030-01-01".to_string()),
                    ..RoleAttributes::default()
                },
                Some("App role"),
            ),
            member_of: vec!["readonly".to_string()],
            grants,
            server_version: 170_000,
            is_current_user: false,
        };
        let script = role_script(&details).unwrap();
        assert_eq!(
            script,
            concat!(
                "CREATE ROLE \"app\" WITH LOGIN VALID UNTIL '2030-01-01 00:00:00+00';\n",
                "COMMENT ON ROLE \"app\" IS 'App role';\n",
                "GRANT \"readonly\" TO \"app\";\n",
                "GRANT CONNECT ON DATABASE \"app\" TO \"app\";\n",
                "GRANT SELECT ON TABLE \"public\".\"orders\" TO \"app\";\n",
                "GRANT INSERT ON TABLE \"public\".\"orders\" TO \"app\" WITH GRANT OPTION;"
            )
        );
        assert!(!script.contains("REFERENCES"));
        assert!(!script.contains("TEMPORARY"));
    }

    #[test]
    fn role_script_omits_comment_when_none() {
        let details = RoleDetails {
            role: role("empty", RoleAttributes::default(), None),
            member_of: Vec::new(),
            grants: RoleGrants::new(),
            server_version: 160_000,
            is_current_user: false,
        };
        assert_eq!(role_script(&details).unwrap(), "CREATE ROLE \"empty\";");
    }

    #[test]
    fn role_change_sql_rejects_invalid_change() {
        let invalid = change(None, spec(""));
        assert!(matches!(
            role_change_sql(&invalid, PasswordSql::Redacted),
            Err(CoreError::Query(_))
        ));
    }

    #[test]
    fn role_script_rejects_invalid_valid_until() {
        let details = RoleDetails {
            role: role(
                "bad",
                RoleAttributes {
                    valid_until: Some("nope".to_string()),
                    ..RoleAttributes::default()
                },
                None,
            ),
            member_of: Vec::new(),
            grants: RoleGrants::new(),
            server_version: 160_000,
            is_current_user: false,
        };
        assert!(matches!(role_script(&details), Err(CoreError::Query(_))));
    }
}
