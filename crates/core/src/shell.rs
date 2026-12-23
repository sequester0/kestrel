//! Connection details handed to an interactive terminal shell.

use std::fmt;

/// Material needed to launch an interactive shell scoped to a connection.
///
/// The kubeconfig may contain credentials, so its [`Debug`] representation is always redacted and
/// callers must never write it to logs or error messages.
#[derive(Clone, PartialEq, Eq)]
pub struct ShellContext {
    /// Isolated kubeconfig contents (JSON, which is valid YAML) for the shell.
    pub kubeconfig: String,
    /// Context name selected inside `kubeconfig`.
    pub context: String,
    /// Namespace scoped to the shell session.
    pub namespace: String,
    /// Non-fatal notices to show to the user before opening the shell.
    pub warnings: Vec<String>,
}

impl fmt::Debug for ShellContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellContext")
            .field("kubeconfig", &"<redacted>")
            .field("context", &self.context)
            .field("namespace", &self.namespace)
            .field("warnings", &self.warnings)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_kubeconfig() {
        let context = ShellContext {
            kubeconfig: "token: super-secret".to_string(),
            context: "dev".to_string(),
            namespace: "default".to_string(),
            warnings: Vec::new(),
        };
        let debug = format!("{context:?}");
        assert!(debug.contains("kubeconfig: \"<redacted>\""));
        assert!(!debug.contains("super-secret"));
    }
}
