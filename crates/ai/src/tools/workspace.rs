//! Workspace-level tools (`list_connections`).

use kestrel_core::AgentScope;

use crate::policy;
use crate::tools::{ToolError, ToolOutput};

/// Lists alias, display name, service kind, environment and active database only.
///
/// Profile UUIDs, hosts, ports and usernames are deliberately never exposed.
pub(crate) fn list_connections(scope: &AgentScope) -> Result<ToolOutput, ToolError> {
    let mut lines = Vec::new();
    lines.push("alias | name | kind | environment | database".to_string());
    let connections = policy::in_scope_connections(scope).collect::<Vec<_>>();
    if connections.is_empty() {
        lines.push("(no connections in scope)".to_string());
    }
    for connection in connections {
        let database = connection
            .database
            .as_deref()
            .or(connection.profile.database.as_deref())
            .map(str::trim)
            .filter(|database| !database.is_empty())
            .unwrap_or("(default)");
        lines.push(format!(
            "{} | {} | {} | {} | {}",
            connection.alias,
            connection.profile.name,
            connection.profile.kind.label(),
            connection.profile.environment.label(),
            database
        ));
    }
    Ok(ToolOutput::text(
        "Connections in scope",
        lines.join("\n"),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{
        AgentScope, AuthMethod, ConnectionProfile, Environment, ScopedConnection, SecretKey,
        ServiceKind,
    };
    use uuid::Uuid;

    #[test]
    fn list_connections_never_exposes_host_port_username_or_uuid() {
        let profile = ConnectionProfile::new(
            "Prod Postgres",
            ServiceKind::Postgres,
            Environment::Prod,
            "prod.db.internal",
            AuthMethod::Credentials {
                username: "secret_admin".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        let profile_id = profile.id;
        let scope = AgentScope {
            environment: Environment::Prod,
            active: Some(profile_id),
            connections: vec![ScopedConnection {
                alias: "c1".to_string(),
                profile,
                database: Some("app".to_string()),
            }],
        };
        let output = list_connections(&scope).unwrap();
        let body = output.body;
        assert!(body.contains("c1 | Prod Postgres | PostgreSQL | Prod | app"));
        assert!(!body.contains(&profile_id.to_string()));
        assert!(!body.contains("prod.db.internal"));
        assert!(!body.contains("5432"));
        assert!(!body.contains("secret_admin"));
        assert!(output.connection.is_none());
    }
}
