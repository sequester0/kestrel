//! Server administration models and the [`SqlAdminProvider`] capability trait.
//!
//! Providers expose roles, tablespaces, principals and linked servers through these
//! database-agnostic types so the UI never depends on a concrete driver.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use async_trait::async_trait;

use crate::error::{CoreError, CoreResult};

/// Top-level categories of server administration objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AdminObjectKind {
    /// Database roles (PostgreSQL roles, SQL Server server roles in the future).
    Roles,
    /// Tablespaces (PostgreSQL).
    Tablespaces,
    /// Server-level principals (logins and server roles in SQL Server).
    ServerPrincipals,
    /// Linked servers (SQL Server).
    LinkedServers,
    /// Database-level principals (users and roles in SQL Server).
    DatabasePrincipals,
}

impl AdminObjectKind {
    /// Human readable label used by the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Roles => "Roles",
            Self::Tablespaces => "Tablespaces",
            Self::ServerPrincipals => "Server Principals",
            Self::LinkedServers => "Linked Servers",
            Self::DatabasePrincipals => "Database Principals",
        }
    }

    /// Whether the object kind belongs to the current database rather than the whole server.
    pub fn is_database_scoped(self) -> bool {
        matches!(self, Self::DatabasePrincipals)
    }
}

/// One administration object of any supported kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminObject {
    /// A database role.
    Role(RoleInfo),
    /// A tablespace.
    Tablespace(TablespaceInfo),
    /// A server or database principal.
    Principal(PrincipalInfo),
    /// A linked server.
    LinkedServer(LinkedServerInfo),
}

impl AdminObject {
    /// Name of the object.
    pub fn name(&self) -> &str {
        match self {
            Self::Role(role) => &role.name,
            Self::Tablespace(tablespace) => &tablespace.name,
            Self::Principal(principal) => &principal.name,
            Self::LinkedServer(server) => &server.name,
        }
    }
}

/// Result of listing one kind of administration object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminObjectList {
    /// Objects found.
    pub objects: Vec<AdminObject>,
    /// Whether the server hid some objects because the caller lacks permission.
    pub partial: bool,
}

/// PostgreSQL role attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleAttributes {
    /// `LOGIN` / `NOLOGIN`.
    pub can_login: bool,
    /// `SUPERUSER` / `NOSUPERUSER`.
    pub superuser: bool,
    /// `CREATEDB` / `NOCREATEDB`.
    pub create_db: bool,
    /// `CREATEROLE` / `NOCREATEROLE`.
    pub create_role: bool,
    /// `INHERIT` / `NOINHERIT`.
    pub inherit: bool,
    /// `REPLICATION` / `NOREPLICATION`.
    pub replication: bool,
    /// `BYPASSRLS` / `NOBYPASSRLS`.
    pub bypass_rls: bool,
    /// `CONNECTION LIMIT`; `-1` means unlimited.
    pub connection_limit: i32,
    /// Optional password expiry timestamp.
    pub valid_until: Option<String>,
}

impl Default for RoleAttributes {
    fn default() -> Self {
        Self {
            can_login: false,
            superuser: false,
            create_db: false,
            create_role: false,
            inherit: true,
            replication: false,
            bypass_rls: false,
            connection_limit: -1,
            valid_until: None,
        }
    }
}

/// Summary of one role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleInfo {
    /// Role name.
    pub name: String,
    /// Optional role comment.
    pub comment: Option<String>,
    /// Role attributes.
    pub attributes: RoleAttributes,
    /// Whether this is a built-in system role (`pg_*`).
    pub is_system: bool,
}

/// Summary of one tablespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TablespaceInfo {
    /// Tablespace name.
    pub name: String,
    /// Owner role name.
    pub owner: String,
    /// Filesystem location, when reported.
    pub location: Option<String>,
    /// Optional comment.
    pub comment: Option<String>,
}

/// Summary of one server or database principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrincipalInfo {
    /// Principal name.
    pub name: String,
    /// Short type code (`S`, `U`, `G`, `R`, ...).
    pub type_code: String,
    /// Human readable type description.
    pub type_desc: String,
    /// Whether the principal is a role.
    pub is_role: bool,
    /// Whether the principal is a fixed built-in role.
    pub is_fixed: bool,
    /// Whether the principal is disabled.
    pub is_disabled: bool,
    /// Default database, when applicable.
    pub default_database: Option<String>,
    /// Default schema, when applicable.
    pub default_schema: Option<String>,
    /// Mapped server login, when applicable.
    pub login_name: Option<String>,
    /// Owning principal, when reported.
    pub owner: Option<String>,
}

/// Summary of one linked server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedServerInfo {
    /// Linked server name.
    pub name: String,
    /// Product name.
    pub product: Option<String>,
    /// OLE DB provider name.
    pub provider: Option<String>,
    /// Network data source.
    pub data_source: Option<String>,
    /// Default catalog.
    pub catalog: Option<String>,
}

/// Object on which PostgreSQL privileges can be granted.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GrantTarget {
    /// A database, identified by name.
    Database(String),
    /// A schema, identified by name.
    Schema(String),
    /// A table/view, identified by schema and name.
    Table {
        /// Schema name.
        schema: String,
        /// Relation name.
        name: String,
    },
    /// A sequence, identified by schema and name.
    Sequence {
        /// Schema name.
        schema: String,
        /// Sequence name.
        name: String,
    },
}

/// PostgreSQL privilege kinds managed by Kestrel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Privilege {
    /// `SELECT`.
    Select,
    /// `INSERT`.
    Insert,
    /// `UPDATE`.
    Update,
    /// `DELETE`.
    Delete,
    /// `TRUNCATE`.
    Truncate,
    /// `REFERENCES`.
    References,
    /// `TRIGGER`.
    Trigger,
    /// `MAINTAIN` (PostgreSQL 17+).
    Maintain,
    /// `USAGE`.
    Usage,
    /// `CREATE`.
    Create,
    /// `CONNECT`.
    Connect,
    /// `TEMPORARY`.
    Temporary,
}

impl Privilege {
    /// Parses a PostgreSQL privilege name, ignoring ASCII case.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "SELECT" => Some(Self::Select),
            "INSERT" => Some(Self::Insert),
            "UPDATE" => Some(Self::Update),
            "DELETE" => Some(Self::Delete),
            "TRUNCATE" => Some(Self::Truncate),
            "REFERENCES" => Some(Self::References),
            "TRIGGER" => Some(Self::Trigger),
            "MAINTAIN" => Some(Self::Maintain),
            "USAGE" => Some(Self::Usage),
            "CREATE" => Some(Self::Create),
            "CONNECT" => Some(Self::Connect),
            "TEMPORARY" => Some(Self::Temporary),
            _ => None,
        }
    }

    /// SQL keyword for this privilege.
    pub fn as_sql(self) -> &'static str {
        match self {
            Self::Select => "SELECT",
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
            Self::Truncate => "TRUNCATE",
            Self::References => "REFERENCES",
            Self::Trigger => "TRIGGER",
            Self::Maintain => "MAINTAIN",
            Self::Usage => "USAGE",
            Self::Create => "CREATE",
            Self::Connect => "CONNECT",
            Self::Temporary => "TEMPORARY",
        }
    }

    /// Privileges that PostgreSQL accepts for `target` on `server_version`.
    ///
    /// `server_version` uses the numeric `server_version_num` format (for example `170000`).
    pub fn allowed_for(target: &GrantTarget, server_version: u32) -> &'static [Privilege] {
        const TABLE: &[Privilege] = &[
            Privilege::Select,
            Privilege::Insert,
            Privilege::Update,
            Privilege::Delete,
            Privilege::Truncate,
            Privilege::References,
            Privilege::Trigger,
        ];
        const TABLE_PG17: &[Privilege] = &[
            Privilege::Select,
            Privilege::Insert,
            Privilege::Update,
            Privilege::Delete,
            Privilege::Truncate,
            Privilege::References,
            Privilege::Trigger,
            Privilege::Maintain,
        ];
        const SEQUENCE: &[Privilege] = &[Privilege::Usage, Privilege::Select, Privilege::Update];
        const SCHEMA: &[Privilege] = &[Privilege::Usage, Privilege::Create];
        const DATABASE: &[Privilege] =
            &[Privilege::Create, Privilege::Connect, Privilege::Temporary];

        match target {
            GrantTarget::Table { .. } => {
                if server_version >= 170_000 {
                    TABLE_PG17
                } else {
                    TABLE
                }
            }
            GrantTarget::Sequence { .. } => SEQUENCE,
            GrantTarget::Schema(_) => SCHEMA,
            GrantTarget::Database(_) => DATABASE,
        }
    }
}

/// An existing privilege held by a role on one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingPrivilege {
    /// Whether the role may pass the privilege on (`WITH GRANT OPTION`).
    pub grantable: bool,
    /// Role (or `PUBLIC`) through which the privilege is held indirectly, when not a direct grant.
    pub locked_by: Option<String>,
    /// Whether the privilege follows from ownership rather than an explicit grant.
    pub via_ownership: bool,
}

/// Effective grants of a role keyed by target and privilege.
pub type RoleGrants = BTreeMap<GrantTarget, BTreeMap<Privilege, ExistingPrivilege>>;

/// Full details of one role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleDetails {
    /// Role summary.
    pub role: RoleInfo,
    /// Roles this role is a member of.
    pub member_of: Vec<String>,
    /// Effective grants grouped by target.
    pub grants: RoleGrants,
    /// Server numeric version (`server_version_num`).
    pub server_version: u32,
    /// Whether this role is the current session user.
    pub is_current_user: bool,
}

/// Details of a server or database principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrincipalDetails {
    /// Roles the principal is a member of.
    pub member_of: Vec<String>,
    /// Direct permissions granted to the principal.
    pub permissions: Vec<PrincipalPermission>,
}

/// One permission row for a principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrincipalPermission {
    /// Permission state (`GRANT`, `DENY`, ...).
    pub state: String,
    /// Permission name.
    pub permission: String,
    /// Securable class.
    pub class: String,
    /// Securable name, when applicable.
    pub securable: Option<String>,
}

/// Secret text that is never printed or serialized.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretText(String);

impl SecretText {
    /// Creates a new secret text wrapper.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Exposes the wrapped text at the point of use.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether the wrapped text is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretText(***)")
    }
}

/// Desired state of one role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleSpec {
    /// Desired role name.
    pub name: String,
    /// Desired comment.
    pub comment: Option<String>,
    /// Desired role attributes.
    pub attributes: RoleAttributes,
    /// Desired privileges grouped by target.
    pub grants: BTreeMap<GrantTarget, BTreeSet<Privilege>>,
}

/// A role creation or modification request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleChange {
    /// Existing role details when modifying; `None` when creating.
    pub original: Option<RoleDetails>,
    /// Desired role state.
    pub desired: RoleSpec,
    /// Optional new password.
    pub password: Option<SecretText>,
}

/// Server administration capability.
#[async_trait]
pub trait SqlAdminProvider: Send + Sync + 'static {
    /// Administration object kinds supported by this provider.
    fn admin_object_kinds(&self) -> &'static [AdminObjectKind];

    /// Lists administration objects of `kind`.
    async fn list_admin_objects(&self, kind: AdminObjectKind) -> CoreResult<AdminObjectList>;

    /// Loads full details of one role.
    async fn role_details(&self, _role: &str) -> CoreResult<RoleDetails> {
        Err(CoreError::Unsupported(
            "role details are not supported by this provider",
        ))
    }

    /// Loads details of one server or database principal.
    async fn principal_details(
        &self,
        _kind: AdminObjectKind,
        _name: &str,
    ) -> CoreResult<PrincipalDetails> {
        Err(CoreError::Unsupported(
            "principal details are not supported by this provider",
        ))
    }

    /// Applies a role creation or modification change.
    async fn apply_role_change(&self, _change: RoleChange) -> CoreResult<()> {
        Err(CoreError::Unsupported(
            "role changes are not supported by this provider",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_object_kinds_have_labels_and_scopes() {
        assert_eq!(AdminObjectKind::Roles.label(), "Roles");
        assert_eq!(AdminObjectKind::Tablespaces.label(), "Tablespaces");
        assert_eq!(
            AdminObjectKind::ServerPrincipals.label(),
            "Server Principals"
        );
        assert_eq!(AdminObjectKind::LinkedServers.label(), "Linked Servers");
        assert_eq!(
            AdminObjectKind::DatabasePrincipals.label(),
            "Database Principals"
        );
        for kind in [
            AdminObjectKind::Roles,
            AdminObjectKind::Tablespaces,
            AdminObjectKind::ServerPrincipals,
            AdminObjectKind::LinkedServers,
        ] {
            assert!(!kind.is_database_scoped());
        }
        assert!(AdminObjectKind::DatabasePrincipals.is_database_scoped());
    }

    #[test]
    fn admin_object_name_dispatches_by_variant() {
        let role = AdminObject::Role(RoleInfo {
            name: "app".to_string(),
            comment: None,
            attributes: RoleAttributes::default(),
            is_system: false,
        });
        assert_eq!(role.name(), "app");

        let tablespace = AdminObject::Tablespace(TablespaceInfo {
            name: "fast".to_string(),
            owner: "postgres".to_string(),
            location: None,
            comment: None,
        });
        assert_eq!(tablespace.name(), "fast");

        let principal = AdminObject::Principal(PrincipalInfo {
            name: "sa".to_string(),
            type_code: "S".to_string(),
            type_desc: "SQL_LOGIN".to_string(),
            is_role: false,
            is_fixed: false,
            is_disabled: false,
            default_database: None,
            default_schema: None,
            login_name: None,
            owner: None,
        });
        assert_eq!(principal.name(), "sa");

        let linked = AdminObject::LinkedServer(LinkedServerInfo {
            name: "reporting".to_string(),
            product: None,
            provider: None,
            data_source: None,
            catalog: None,
        });
        assert_eq!(linked.name(), "reporting");
    }

    #[test]
    fn role_attributes_defaults_match_postgresql() {
        let attributes = RoleAttributes::default();
        assert!(!attributes.can_login);
        assert!(!attributes.superuser);
        assert!(!attributes.create_db);
        assert!(!attributes.create_role);
        assert!(attributes.inherit);
        assert!(!attributes.replication);
        assert!(!attributes.bypass_rls);
        assert_eq!(attributes.connection_limit, -1);
        assert_eq!(attributes.valid_until, None);
    }

    #[test]
    fn privilege_parsing_and_sql_roundtrip() {
        let all = [
            (Privilege::Select, "SELECT"),
            (Privilege::Insert, "INSERT"),
            (Privilege::Update, "UPDATE"),
            (Privilege::Delete, "DELETE"),
            (Privilege::Truncate, "TRUNCATE"),
            (Privilege::References, "REFERENCES"),
            (Privilege::Trigger, "TRIGGER"),
            (Privilege::Maintain, "MAINTAIN"),
            (Privilege::Usage, "USAGE"),
            (Privilege::Create, "CREATE"),
            (Privilege::Connect, "CONNECT"),
            (Privilege::Temporary, "TEMPORARY"),
        ];
        for (privilege, sql) in all {
            assert_eq!(privilege.as_sql(), sql);
            assert_eq!(Privilege::parse(sql), Some(privilege));
            assert_eq!(Privilege::parse(&sql.to_ascii_lowercase()), Some(privilege));
        }
        assert_eq!(Privilege::parse("EXECUTE"), None);
        assert_eq!(Privilege::parse(""), None);
    }

    #[test]
    fn maintain_is_only_allowed_on_pg17_tables() {
        let table = GrantTarget::Table {
            schema: "public".to_string(),
            name: "orders".to_string(),
        };
        assert!(!Privilege::allowed_for(&table, 160_000).contains(&Privilege::Maintain));
        assert!(Privilege::allowed_for(&table, 170_000).contains(&Privilege::Maintain));
        assert!(Privilege::allowed_for(&table, 160_000).contains(&Privilege::Select));

        let sequence = GrantTarget::Sequence {
            schema: "public".to_string(),
            name: "seq".to_string(),
        };
        assert_eq!(
            Privilege::allowed_for(&sequence, 170_000),
            &[Privilege::Usage, Privilege::Select, Privilege::Update]
        );
        assert_eq!(
            Privilege::allowed_for(&GrantTarget::Schema("public".to_string()), 160_000),
            &[Privilege::Usage, Privilege::Create]
        );
        assert_eq!(
            Privilege::allowed_for(&GrantTarget::Database("app".to_string()), 160_000),
            &[Privilege::Create, Privilege::Connect, Privilege::Temporary]
        );
    }

    #[test]
    fn secret_text_debug_never_reveals_value() {
        let secret = SecretText::new("very-secret");
        assert_eq!(format!("{secret:?}"), "SecretText(***)");
        assert_eq!(secret.expose(), "very-secret");
        assert!(!secret.is_empty());
        assert!(SecretText::new("").is_empty());

        let change = RoleChange {
            original: None,
            desired: RoleSpec {
                name: "app".to_string(),
                comment: None,
                attributes: RoleAttributes::default(),
                grants: BTreeMap::new(),
            },
            password: Some(secret),
        };
        let debug = format!("{change:?}");
        assert!(!debug.contains("very-secret"));
        assert!(debug.contains("SecretText(***)"));
    }
}
