//! Generic resource browsing contract shared by cluster and orchestration providers.
//!
//! A [`ResourceProvider`] exposes a kind tree (for example namespaces that contain pods) plus
//! list/inspect operations. The UI renders any provider through this interface, so Kubernetes and
//! future resource backends never need their own panel code.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::error::CoreResult;
use crate::provider::{ConnectionProvider, LogTarget};

/// Kind of browseable resource.
///
/// [`ResourceKind::Other`] keeps the contract forward compatible: providers can expose their own
/// kinds without a core release, and the UI renders the stored label verbatim.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ResourceKind {
    /// Kubernetes namespace / project.
    Namespace,
    /// Pod or similar single-container workload.
    Pod,
    /// Deployment or similar replicated workload.
    Deployment,
    /// Service / network endpoint.
    Service,
    /// Provider specific kind, rendered with the stored label.
    Other(String),
}

impl ResourceKind {
    /// Singular label used by the UI.
    pub fn label(&self) -> &str {
        match self {
            Self::Namespace => "Namespace",
            Self::Pod => "Pod",
            Self::Deployment => "Deployment",
            Self::Service => "Service",
            Self::Other(label) => label.as_str(),
        }
    }

    /// Plural label used for list headers.
    ///
    /// Custom kinds cannot be pluralized portably, so they keep their stored label.
    pub fn plural_label(&self) -> &str {
        match self {
            Self::Namespace => "Namespaces",
            Self::Pod => "Pods",
            Self::Deployment => "Deployments",
            Self::Service => "Services",
            Self::Other(label) => label.as_str(),
        }
    }
}

/// Stable reference to one resource.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResourceRef {
    /// Kind of the referenced resource.
    pub kind: ResourceKind,
    /// Namespace/project, when the kind is namespaced.
    pub namespace: Option<String>,
    /// Resource name.
    pub name: String,
}

/// Severity bucket the UI colors a row with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatusLevel {
    /// Healthy.
    Ok,
    /// Working toward the desired state.
    Progressing,
    /// Degraded but still serving.
    Warning,
    /// Failed.
    Error,
    /// The provider could not determine a level.
    #[default]
    Unknown,
}

/// One row of a resource list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceSummary {
    /// Identifies the resource.
    pub reference: ResourceRef,
    /// Short status text (`Running`, `1/2 Ready`, `Active`, ...).
    pub status: Option<String>,
    /// Severity bucket for `status`.
    pub level: StatusLevel,
    /// Secondary detail line (`Ready`, `Restarts: 3`, ...).
    pub detail: Option<String>,
    /// Human readable age (`3d`, `12m`, ...).
    pub age: Option<String>,
    /// Container names, when the kind has containers.
    pub containers: Vec<String>,
}

/// Full description of one resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceDetail {
    /// YAML manifest of the resource.
    pub yaml: String,
    /// `describe`-style text with events and conditions.
    pub describe: String,
}

/// Browsing capability for providers whose resources form a kind tree.
#[async_trait]
pub trait ResourceProvider: ConnectionProvider {
    /// Kinds shown at the top level of the resource browser.
    fn root_kinds(&self) -> &[ResourceKind];

    /// Kinds nested under `parent`, empty when `parent` has no children.
    fn child_kinds(&self, parent: &ResourceKind) -> &[ResourceKind];

    /// Lists resources of `kind`, optionally scoped to a single namespace.
    async fn list(
        &self,
        kind: &ResourceKind,
        namespace: Option<&str>,
    ) -> CoreResult<Vec<ResourceSummary>>;

    /// Lists resources of `kind` across every namespace.
    async fn list_all_namespaces(&self, _kind: &ResourceKind) -> CoreResult<Vec<ResourceSummary>> {
        Err(CoreError::Unsupported(
            "all-namespace listing is not supported by this provider",
        ))
    }

    /// Fetches the YAML and describe text of one resource.
    async fn inspect(&self, reference: &ResourceRef) -> CoreResult<ResourceDetail>;

    /// Log stream target for `reference`, when the resource exposes logs.
    fn log_target(&self, _reference: &ResourceRef, _container: Option<&str>) -> Option<LogTarget> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_labels_and_plurals() {
        assert_eq!(ResourceKind::Namespace.label(), "Namespace");
        assert_eq!(ResourceKind::Namespace.plural_label(), "Namespaces");
        assert_eq!(ResourceKind::Pod.label(), "Pod");
        assert_eq!(ResourceKind::Pod.plural_label(), "Pods");
        assert_eq!(ResourceKind::Deployment.label(), "Deployment");
        assert_eq!(ResourceKind::Deployment.plural_label(), "Deployments");
        assert_eq!(ResourceKind::Service.label(), "Service");
        assert_eq!(ResourceKind::Service.plural_label(), "Services");
    }

    #[test]
    fn other_kind_keeps_its_label() {
        let kind = ResourceKind::Other("CronJob".to_string());
        assert_eq!(kind.label(), "CronJob");
        assert_eq!(kind.plural_label(), "CronJob");
    }

    #[test]
    fn summary_and_detail_serde_roundtrip() {
        let reference = ResourceRef {
            kind: ResourceKind::Pod,
            namespace: Some("prod".to_string()),
            name: "api-0".to_string(),
        };
        let summary = ResourceSummary {
            reference: reference.clone(),
            status: Some("Running".to_string()),
            level: StatusLevel::Ok,
            detail: Some("Ready 2/2".to_string()),
            age: Some("3d".to_string()),
            containers: vec!["api".to_string(), "sidecar".to_string()],
        };
        let json = serde_json::to_string(&summary).unwrap();
        let back: ResourceSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(back, summary);

        let detail = ResourceDetail {
            yaml: "kind: Pod".to_string(),
            describe: "Name: api-0".to_string(),
        };
        let json = serde_json::to_string(&detail).unwrap();
        let back: ResourceDetail = serde_json::from_str(&json).unwrap();
        assert_eq!(back, detail);
    }

    #[test]
    fn status_level_defaults_to_unknown() {
        assert_eq!(StatusLevel::default(), StatusLevel::Unknown);
        assert_ne!(StatusLevel::Ok, StatusLevel::Unknown);
    }
}
