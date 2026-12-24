//! Importers for connection profiles exported from other database tools.
//!
//! The module is intentionally split into small, tool-specific submodules. Each importer maps
//! foreign connection metadata into Kestrel's [`ConnectionProfile`] and returns plaintext secrets
//! separately so the caller can persist them in the secret store.

use std::fmt;

use crate::profile::ConnectionProfile;

pub mod datagrip;
pub mod dbeaver;

/// A connection imported from another tool, ready to be stored as a Kestrel profile.
#[derive(Clone, PartialEq, Eq)]
pub struct ImportedConnection {
    /// The mapped profile. Its id already matches the `secret_key` of a credentials auth method.
    pub profile: ConnectionProfile,
    /// Plaintext password decrypted from the source, if one was available.
    pub secret: Option<String>,
    /// Identifier of the connection in the source application.
    pub source_id: String,
    /// Whether a non-empty password was recovered for this connection.
    pub has_password: bool,
    /// Non-fatal issues encountered while importing this connection.
    pub warnings: Vec<String>,
}

impl fmt::Debug for ImportedConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportedConnection")
            .field("profile", &self.profile)
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .field("source_id", &self.source_id)
            .field("has_password", &self.has_password)
            .field("warnings", &self.warnings)
            .finish()
    }
}

/// A source connection that could not be imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedConnection {
    /// Display name of the connection in the source application.
    pub name: String,
    /// Driver or provider name reported by the source application.
    pub driver: String,
    /// Human-readable reason why the connection was skipped.
    pub reason: String,
}

/// Result of importing connections from a single export file or local workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Human-readable description of the imported source.
    pub source_label: String,
    /// Connections that were mapped to Kestrel profiles.
    pub imported: Vec<ImportedConnection>,
    /// Connections that were intentionally skipped.
    pub skipped: Vec<SkippedConnection>,
    /// Warning shown when credentials could not be decrypted.
    pub credentials_warning: Option<String>,
}
