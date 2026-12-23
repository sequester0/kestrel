//! PostgreSQL administration row mapping and transaction verification helpers.

use kestrel_core::role_ddl::normalize_valid_until;
use kestrel_core::{
    CoreError, CoreResult, ExistingPrivilege, GrantTarget, Privilege, RoleAttributes, RoleChange,
    RoleGrants, RoleInfo, TablespaceInfo,
};
use tokio_postgres::Row;

use crate::provider::map_pg_error;

/// Maps one `LIST_ROLES` row to a [`RoleInfo`] and the `is_current_user` flag.
pub(crate) fn map_role_row(row: &Row) -> CoreResult<(RoleInfo, bool)> {
    let name: String = row.try_get("role_name").map_err(map_pg_error)?;
    let comment: Option<String> = row.try_get("comment").map_err(map_pg_error)?;
    let valid_until: Option<String> = row.try_get("valid_until").map_err(map_pg_error)?;
    let is_system: bool = row.try_get("is_system").map_err(map_pg_error)?;
    let is_current_user: bool = row.try_get("is_current_user").map_err(map_pg_error)?;
    let attributes = RoleAttributes {
        can_login: row.try_get("can_login").map_err(map_pg_error)?,
        superuser: row.try_get("superuser").map_err(map_pg_error)?,
        create_db: row.try_get("create_db").map_err(map_pg_error)?,
        create_role: row.try_get("create_role").map_err(map_pg_error)?,
        inherit: row.try_get("inherit").map_err(map_pg_error)?,
        replication: row.try_get("replication").map_err(map_pg_error)?,
        bypass_rls: row.try_get("bypass_rls").map_err(map_pg_error)?,
        connection_limit: row.try_get("connection_limit").map_err(map_pg_error)?,
        valid_until,
    };
    Ok((
        RoleInfo {
            name,
            comment,
            attributes,
            is_system,
        },
        is_current_user,
    ))
}

/// Maps one `LIST_TABLESPACES` row.
pub(crate) fn map_tablespace_row(row: &Row) -> CoreResult<TablespaceInfo> {
    Ok(TablespaceInfo {
        name: row.try_get("tablespace_name").map_err(map_pg_error)?,
        owner: row.try_get("owner").map_err(map_pg_error)?,
        location: row.try_get("location").map_err(map_pg_error)?,
        comment: row.try_get("comment").map_err(map_pg_error)?,
    })
}

/// Maps one `ROLE_MEMBERSHIPS` row.
pub(crate) fn map_membership_row(row: &Row) -> CoreResult<String> {
    row.try_get("role_name").map_err(map_pg_error)
}

/// Maps a `ROLE_GRANTS` row, skipping privilege names Kestrel does not manage.
pub(crate) fn map_grant_row(
    row: &Row,
) -> CoreResult<Option<(GrantTarget, Privilege, ExistingPrivilege)>> {
    let privilege_type: String = row.try_get("privilege_type").map_err(map_pg_error)?;
    let target_kind: String = row.try_get("target_kind").map_err(map_pg_error)?;
    let schema_name: Option<String> = row.try_get("schema_name").map_err(map_pg_error)?;
    let object_name: Option<String> = row.try_get("object_name").map_err(map_pg_error)?;
    let database_name: Option<String> = row.try_get("database_name").map_err(map_pg_error)?;
    let grantable: bool = row.try_get("grantable").map_err(map_pg_error)?;
    let via_ownership: bool = row.try_get("via_ownership").map_err(map_pg_error)?;
    let locked_by: Option<String> = row.try_get("locked_by").map_err(map_pg_error)?;

    let Some(privilege) = Privilege::parse(&privilege_type) else {
        return Ok(None);
    };

    let target = match target_kind.as_str() {
        "table" => GrantTarget::Table {
            schema: required_grant_part(schema_name, "schema_name")?,
            name: required_grant_part(object_name, "object_name")?,
        },
        "sequence" => GrantTarget::Sequence {
            schema: required_grant_part(schema_name, "schema_name")?,
            name: required_grant_part(object_name, "object_name")?,
        },
        "schema" => GrantTarget::Schema(required_grant_part(schema_name, "schema_name")?),
        "database" => GrantTarget::Database(required_grant_part(database_name, "database_name")?),
        other => {
            return Err(CoreError::Query(format!(
                "unknown grant target kind returned by server: {other}"
            )));
        }
    };

    Ok(Some((
        target,
        privilege,
        ExistingPrivilege {
            grantable,
            locked_by,
            via_ownership,
        },
    )))
}

fn required_grant_part(value: Option<String>, column: &str) -> CoreResult<String> {
    value.ok_or_else(|| {
        CoreError::Query(format!(
            "grant row returned a NULL {column} for an object target"
        ))
    })
}

/// Collects `ROLE_GRANTS` rows into a [`RoleGrants`] map.
pub(crate) fn collect_grants<'a>(
    rows: impl IntoIterator<Item = &'a Row>,
) -> CoreResult<RoleGrants> {
    let mut grants = RoleGrants::new();
    for row in rows {
        if let Some((target, privilege, existing)) = map_grant_row(row)? {
            grants
                .entry(target)
                .or_default()
                .insert(privilege, existing);
        }
    }
    Ok(grants)
}

/// Compares the desired role state against a freshly loaded state inside the transaction.
pub(crate) fn verification_failures(
    change: &RoleChange,
    final_role: &RoleInfo,
    final_grants: &RoleGrants,
) -> Vec<String> {
    let mut failures = Vec::new();
    let desired = &change.desired;

    if final_role.name != desired.name {
        failures.push(format!(
            "role name expected {:?}, got {:?}",
            desired.name, final_role.name
        ));
    }
    if final_role.comment != desired.comment {
        failures.push("role comment was not applied".to_string());
    }
    compare_attributes(&mut failures, &desired.attributes, &final_role.attributes);

    for (target, privileges) in &desired.grants {
        for privilege in privileges {
            let present = final_grants
                .get(target)
                .is_some_and(|map| map.contains_key(privilege));
            if !present {
                failures.push(format!(
                    "grant {} on {} not in effect",
                    privilege.as_sql(),
                    describe_target(target)
                ));
            }
        }
    }

    if let Some(original) = &change.original {
        for (target, privileges) in &original.grants {
            for (privilege, existing) in privileges {
                let wanted = desired
                    .grants
                    .get(target)
                    .is_some_and(|set| set.contains(privilege));
                if wanted || existing.locked_by.is_some() || existing.via_ownership {
                    continue;
                }
                let still_direct = final_grants
                    .get(target)
                    .and_then(|map| map.get(privilege))
                    .is_some_and(|current| current.locked_by.is_none() && !current.via_ownership);
                if still_direct {
                    failures.push(format!(
                        "revoke {} on {} not in effect",
                        privilege.as_sql(),
                        describe_target(target)
                    ));
                }
            }
        }
    }

    failures
}

fn compare_attributes(
    failures: &mut Vec<String>,
    desired: &RoleAttributes,
    actual: &RoleAttributes,
) {
    compare_bool(failures, "can_login", desired.can_login, actual.can_login);
    compare_bool(failures, "superuser", desired.superuser, actual.superuser);
    compare_bool(failures, "create_db", desired.create_db, actual.create_db);
    compare_bool(
        failures,
        "create_role",
        desired.create_role,
        actual.create_role,
    );
    compare_bool(failures, "inherit", desired.inherit, actual.inherit);
    compare_bool(
        failures,
        "replication",
        desired.replication,
        actual.replication,
    );
    compare_bool(
        failures,
        "bypass_rls",
        desired.bypass_rls,
        actual.bypass_rls,
    );
    if desired.connection_limit != actual.connection_limit {
        failures.push(format!(
            "connection_limit expected {}, got {}",
            desired.connection_limit, actual.connection_limit
        ));
    }
    if canonical_valid_until(desired.valid_until.as_deref())
        != canonical_valid_until(actual.valid_until.as_deref())
    {
        failures.push("valid_until was not applied".to_string());
    }
}

fn compare_bool(failures: &mut Vec<String>, name: &str, expected: bool, actual: bool) {
    if expected != actual {
        failures.push(format!("{name} expected {expected}, got {actual}"));
    }
}

fn canonical_valid_until(value: Option<&str>) -> Option<String> {
    value.map(|raw| normalize_valid_until(raw).unwrap_or_else(|| raw.to_string()))
}

fn describe_target(target: &GrantTarget) -> String {
    match target {
        GrantTarget::Database(name) => format!("DATABASE {name}"),
        GrantTarget::Schema(name) => format!("SCHEMA {name}"),
        GrantTarget::Table { schema, name } => format!("TABLE {schema}.{name}"),
        GrantTarget::Sequence { schema, name } => format!("SEQUENCE {schema}.{name}"),
    }
}

/// Replaces every occurrence of `secret` in `text` with `***`.
pub(crate) fn redact_text(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(secret) if !secret.is_empty() => text.replace(secret, "***"),
        _ => text.to_string(),
    }
}

/// Replaces every occurrence of `secret` in an error message with `***`.
pub(crate) fn redact_error(error: CoreError, secret: Option<&str>) -> CoreError {
    let Some(secret) = secret.filter(|value| !value.is_empty()) else {
        return error;
    };
    let scrub = |message: String| message.replace(secret, "***");
    match error {
        CoreError::Secret(message) => CoreError::Secret(scrub(message)),
        CoreError::SecretNotFound(message) => CoreError::SecretNotFound(scrub(message)),
        CoreError::InvalidProfile(message) => CoreError::InvalidProfile(scrub(message)),
        CoreError::InvalidConfig(message) => CoreError::InvalidConfig(scrub(message)),
        CoreError::Connection(message) => CoreError::Connection(scrub(message)),
        CoreError::Auth(message) => CoreError::Auth(scrub(message)),
        CoreError::Query(message) => CoreError::Query(scrub(message)),
        CoreError::Provider(message) => CoreError::Provider(scrub(message)),
        CoreError::ReadOnlyViolation(message) => CoreError::ReadOnlyViolation(scrub(message)),
        CoreError::CommitUnknown(message) => CoreError::CommitUnknown(scrub(message)),
        CoreError::Internal(message) => CoreError::Internal(scrub(message)),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use kestrel_core::{RoleDetails, RoleSpec};

    use super::*;

    fn role(name: &str, attributes: RoleAttributes, comment: Option<&str>) -> RoleInfo {
        RoleInfo {
            name: name.to_string(),
            comment: comment.map(str::to_string),
            attributes,
            is_system: false,
        }
    }

    fn change(original: Option<RoleDetails>, desired: RoleSpec) -> RoleChange {
        RoleChange {
            original,
            desired,
            password: None,
        }
    }

    fn table() -> GrantTarget {
        GrantTarget::Table {
            schema: "public".to_string(),
            name: "orders".to_string(),
        }
    }

    #[test]
    fn verification_accepts_matching_attributes_comment_and_grants() {
        let attributes = RoleAttributes {
            can_login: true,
            connection_limit: 4,
            valid_until: Some("2030-01-01".to_string()),
            ..RoleAttributes::default()
        };
        let mut grants = RoleGrants::new();
        grants.insert(
            table(),
            BTreeMap::from([(
                Privilege::Select,
                ExistingPrivilege {
                    grantable: false,
                    locked_by: None,
                    via_ownership: false,
                },
            )]),
        );
        let desired = RoleSpec {
            name: "app".to_string(),
            comment: Some("ok".to_string()),
            attributes: attributes.clone(),
            grants: BTreeMap::from([(table(), BTreeSet::from([Privilege::Select]))]),
        };
        let final_role = role(
            "app",
            RoleAttributes {
                valid_until: Some("2030-01-01 00:00:00".to_string()),
                ..attributes
            },
            Some("ok"),
        );
        assert!(verification_failures(&change(None, desired), &final_role, &grants).is_empty());
    }

    #[test]
    fn verification_reports_attribute_grant_and_revoke_failures() {
        let original = RoleDetails {
            role: role(
                "app",
                RoleAttributes {
                    can_login: true,
                    ..RoleAttributes::default()
                },
                None,
            ),
            member_of: Vec::new(),
            grants: RoleGrants::from([(
                table(),
                BTreeMap::from([(
                    Privilege::Insert,
                    ExistingPrivilege {
                        grantable: false,
                        locked_by: None,
                        via_ownership: false,
                    },
                )]),
            )]),
            server_version: 160_000,
            is_current_user: false,
        };
        let desired = RoleSpec {
            name: "app".to_string(),
            comment: Some("new".to_string()),
            attributes: RoleAttributes {
                can_login: false,
                ..RoleAttributes::default()
            },
            grants: BTreeMap::from([(table(), BTreeSet::from([Privilege::Select]))]),
        };
        let final_role = role(
            "app",
            RoleAttributes {
                can_login: true,
                ..RoleAttributes::default()
            },
            None,
        );
        let final_grants = RoleGrants::from([(
            table(),
            BTreeMap::from([(
                Privilege::Insert,
                ExistingPrivilege {
                    grantable: false,
                    locked_by: None,
                    via_ownership: false,
                },
            )]),
        )]);
        let failures =
            verification_failures(&change(Some(original), desired), &final_role, &final_grants);
        let joined = failures.join("; ");
        assert!(joined.contains("comment"), "{joined}");
        assert!(joined.contains("can_login"), "{joined}");
        assert!(joined.contains("grant SELECT"), "{joined}");
        assert!(joined.contains("revoke INSERT"), "{joined}");
    }

    #[test]
    fn verification_accepts_revoke_when_privilege_remains_via_public() {
        let original = RoleDetails {
            role: role("app", RoleAttributes::default(), None),
            member_of: Vec::new(),
            grants: RoleGrants::from([(
                table(),
                BTreeMap::from([(
                    Privilege::Select,
                    ExistingPrivilege {
                        grantable: false,
                        locked_by: None,
                        via_ownership: false,
                    },
                )]),
            )]),
            server_version: 160_000,
            is_current_user: false,
        };
        let desired = RoleSpec {
            name: "app".to_string(),
            comment: None,
            attributes: RoleAttributes::default(),
            grants: BTreeMap::new(),
        };
        let final_role = role("app", RoleAttributes::default(), None);
        let final_grants = RoleGrants::from([(
            table(),
            BTreeMap::from([(
                Privilege::Select,
                ExistingPrivilege {
                    grantable: false,
                    locked_by: Some("PUBLIC".to_string()),
                    via_ownership: false,
                },
            )]),
        )]);
        assert!(
            verification_failures(&change(Some(original), desired), &final_role, &final_grants)
                .is_empty()
        );
    }

    #[test]
    fn redaction_removes_secret_from_error_and_text() {
        let secret = "SCRAM-SHA-256$4096$salt$key";
        let message = format!("failed to apply: {secret}");
        let scrubbed = redact_error(CoreError::Query(message), Some(secret));
        match scrubbed {
            CoreError::Query(message) => {
                assert_eq!(message, "failed to apply: ***");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert_eq!(redact_text("abc", Some(secret)), "abc");
        assert_eq!(redact_text("a secret b", Some("secret")), "a *** b");
    }
}
