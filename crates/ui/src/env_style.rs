//! Single source of truth for how a deployment environment is presented.
//!
//! Every label, badge variant and warning string used by the sidebar, the connection tabs,
//! the status bar and the connection dialog comes from here. The presentation *decision* is
//! kept in pure functions so it can be unit-tested without a window or a theme.

use gpui_kit::component::tag::{Tag, TagVariant};
use gpui_kit::component::{ActiveTheme as _, Sizable as _};
use gpui_kit::{App, Hsla, ParentElement as _};
use kestrel_core::Environment;

/// Environments in the fixed order used by the sidebar.
pub const GROUP_ORDER: [Environment; 3] = [Environment::Prod, Environment::Test, Environment::Dev];

/// Accent family an environment maps onto.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvAccent {
    /// Red/danger accent, reserved for production.
    Danger,
    /// Amber/warning accent.
    Warning,
    /// Green/success accent.
    Success,
}

/// How the environment's tag is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvBadge {
    /// Filled tag in the accent colour. Production only.
    Solid,
    /// Outlined tag in the accent colour.
    Outline,
}

/// Short, upper-case label used on tags and group headers.
pub fn tag_label(environment: Environment) -> &'static str {
    match environment {
        Environment::Prod => "PROD",
        Environment::Test => "TEST",
        Environment::Dev => "DEV",
    }
}

/// Long, human readable label used in prose.
pub fn display_name(environment: Environment) -> &'static str {
    match environment {
        Environment::Prod => "Production",
        Environment::Test => "Test",
        Environment::Dev => "Development",
    }
}

/// Accent family for an environment.
pub fn accent(environment: Environment) -> EnvAccent {
    match environment {
        Environment::Prod => EnvAccent::Danger,
        Environment::Test => EnvAccent::Warning,
        Environment::Dev => EnvAccent::Success,
    }
}

/// Badge styling for an environment.
pub fn badge(environment: Environment) -> EnvBadge {
    match environment {
        Environment::Prod => EnvBadge::Solid,
        Environment::Test | Environment::Dev => EnvBadge::Outline,
    }
}

/// Whether the environment requires the explicit write confirmation checkbox.
pub fn requires_write_confirmation(environment: Environment, read_only: bool) -> bool {
    matches!(environment, Environment::Prod) && !read_only
}

/// Banner shown at the top of a production connection.
pub fn read_only_banner(environment: Environment, read_only: bool) -> Option<&'static str> {
    match (environment, read_only) {
        (Environment::Prod, true) => Some("PRODUCTION — Read-Only"),
        (Environment::Prod, false) => Some("PRODUCTION — Writes enabled"),
        (Environment::Test | Environment::Dev, _) => None,
    }
}

/// Longer warning shown in prose for dangerous environments.
///
/// The production wording follows the effective `read_only` flag so the warning never claims
/// writes are blocked when they are in fact enabled.
pub fn environment_warning(environment: Environment, read_only: bool) -> Option<&'static str> {
    match (environment, read_only) {
        (Environment::Prod, true) => Some(
            "This connection points at production. Write operations are blocked by default and \
             read-only mode is on.",
        ),
        (Environment::Prod, false) => {
            Some("Writes are enabled on production — double-check every statement.")
        }
        (Environment::Test, _) => Some("This connection points at a shared test environment."),
        (Environment::Dev, _) => None,
    }
}

/// Label of the checkbox that must be ticked to save a writable production profile.
pub fn write_confirmation_label(environment: Environment) -> Option<&'static str> {
    match environment {
        Environment::Prod => Some("I understand writes affect production"),
        Environment::Test | Environment::Dev => None,
    }
}

/// Sort key used to keep the environment groups in a stable order.
pub fn group_rank(environment: Environment) -> usize {
    match environment {
        Environment::Prod => 0,
        Environment::Test => 1,
        Environment::Dev => 2,
    }
}

/// Theme colour for an environment's accent.
pub fn accent_color(environment: Environment, cx: &App) -> Hsla {
    let theme = cx.theme();
    match accent(environment) {
        EnvAccent::Danger => theme.danger,
        EnvAccent::Warning => theme.warning,
        EnvAccent::Success => theme.success,
    }
}

/// Small themed tag for an environment (`PROD` is a solid red tag).
pub fn tag(environment: Environment) -> Tag {
    let variant = match accent(environment) {
        EnvAccent::Danger => TagVariant::Danger,
        EnvAccent::Warning => TagVariant::Warning,
        EnvAccent::Success => TagVariant::Success,
    };
    let tag = Tag::new()
        .with_variant(variant)
        .small()
        .child(tag_label(environment));
    match badge(environment) {
        EnvBadge::Solid => tag,
        EnvBadge::Outline => tag.outline(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_is_a_solid_danger_badge() {
        assert_eq!(accent(Environment::Prod), EnvAccent::Danger);
        assert_eq!(badge(Environment::Prod), EnvBadge::Solid);
        assert_eq!(tag_label(Environment::Prod), "PROD");
        assert_eq!(display_name(Environment::Prod), "Production");
    }

    #[test]
    fn test_uses_the_warning_accent() {
        assert_eq!(accent(Environment::Test), EnvAccent::Warning);
        assert_eq!(badge(Environment::Test), EnvBadge::Outline);
        assert_eq!(tag_label(Environment::Test), "TEST");
        assert_eq!(display_name(Environment::Test), "Test");
    }

    #[test]
    fn dev_uses_the_success_accent() {
        assert_eq!(accent(Environment::Dev), EnvAccent::Success);
        assert_eq!(badge(Environment::Dev), EnvBadge::Outline);
        assert_eq!(tag_label(Environment::Dev), "DEV");
        assert_eq!(display_name(Environment::Dev), "Development");
    }

    #[test]
    fn only_production_gets_a_read_only_banner() {
        let banner = read_only_banner(Environment::Prod, true).expect("prod banner");
        assert!(banner.contains("PRODUCTION"));
        assert!(banner.contains("Read-Only"));
        assert_eq!(
            read_only_banner(Environment::Prod, false),
            Some("PRODUCTION — Writes enabled")
        );
        assert_eq!(read_only_banner(Environment::Test, true), None);
        assert_eq!(read_only_banner(Environment::Dev, false), None);
    }

    #[test]
    fn write_confirmation_is_a_production_write_concern() {
        assert!(requires_write_confirmation(Environment::Prod, false));
        assert!(!requires_write_confirmation(Environment::Prod, true));
        assert!(!requires_write_confirmation(Environment::Test, false));
        assert!(!requires_write_confirmation(Environment::Dev, false));

        assert_eq!(
            write_confirmation_label(Environment::Prod),
            Some("I understand writes affect production")
        );
        assert_eq!(write_confirmation_label(Environment::Test), None);
    }

    #[test]
    fn groups_are_ranked_prod_test_dev() {
        assert_eq!(
            GROUP_ORDER,
            [Environment::Prod, Environment::Test, Environment::Dev]
        );
        assert!(group_rank(Environment::Prod) < group_rank(Environment::Test));
        assert!(group_rank(Environment::Test) < group_rank(Environment::Dev));
    }

    #[test]
    fn environment_warnings_are_scoped_to_shared_environments() {
        assert!(environment_warning(Environment::Prod, true).is_some());
        assert!(environment_warning(Environment::Test, false).is_some());
        assert!(environment_warning(Environment::Test, true).is_some());
        assert!(environment_warning(Environment::Dev, false).is_none());
        assert!(environment_warning(Environment::Dev, true).is_none());
    }

    #[test]
    fn production_warning_matches_the_read_only_flag() {
        let locked = environment_warning(Environment::Prod, true).expect("prod read-only warning");
        assert!(locked.contains("blocked"));
        assert!(!locked.contains("Writes are enabled"));

        let writable =
            environment_warning(Environment::Prod, false).expect("prod writable warning");
        assert!(writable.contains("Writes are enabled"));
        assert!(!writable.contains("blocked"));
    }
}
