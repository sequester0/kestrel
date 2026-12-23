//! Light/dark theme switching and persistence.
//!
//! The selected mode is stored in `ui_settings.json` next to `profiles.json`, inside the
//! platform configuration directory, and written from a blocking worker so the UI never touches
//! the filesystem while rendering.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;

use gpui_kit::component::{Theme, ThemeConfig, ThemeMode};
use gpui_kit::{App, Window};
use kestrel_core::CoreResult;
use serde::{Deserialize, Serialize};

use crate::explorer::ExplorerGrouping;
use crate::panels::sql_execution::QueryExecutionMode;
use crate::runtime;

const SETTINGS_FILE: &str = "ui_settings.json";

/// On-disk UI preferences.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct UiSettings {
    #[serde(default)]
    pub theme: ThemeMode,
    #[serde(default)]
    pub explorer_grouping: ExplorerGrouping,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_page_size: Option<u32>,
    #[serde(default)]
    pub sql_execution_mode: QueryExecutionMode,
}

/// Default SQL page size (rows per query) when no preference has been persisted.
pub const DEFAULT_SQL_PAGE_SIZE: Option<usize> = Some(500);

fn settings_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("dev", "kestrel", "kestrel")
        .map(|project_dirs| project_dirs.config_dir().join(SETTINGS_FILE))
}

fn parse_settings(raw: &str) -> Option<UiSettings> {
    serde_json::from_str(raw).ok()
}

fn read_settings() -> Option<UiSettings> {
    let path = settings_path()?;
    let raw = std::fs::read_to_string(path).ok()?;
    parse_settings(&raw)
}

fn write_settings(path: &Path, settings: &UiSettings) -> CoreResult<()> {
    let bytes = serde_json::to_vec_pretty(settings)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)?;
    Ok(())
}

/// Applies `update` to the on-disk settings without losing the other persisted fields.
fn update_settings(cx: &App, update: impl FnOnce(&mut UiSettings) + Send + 'static) {
    let Some(path) = settings_path() else {
        tracing::debug!("configuration directory unavailable; UI settings are not persisted");
        return;
    };

    runtime::spawn_blocking_io(cx, move || -> CoreResult<()> {
        let mut settings = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| parse_settings(&raw))
            .unwrap_or_default();
        update(&mut settings);
        write_settings(&path, &settings)
    })
    .detach();
}

/// Reads the persisted theme mode, if a settings file exists and parses.
pub fn load_theme_mode() -> Option<ThemeMode> {
    read_settings().map(|settings| settings.theme)
}

/// Writes the theme mode asynchronously on the blocking pool.
pub fn persist_theme_mode(mode: ThemeMode, cx: &App) {
    update_settings(cx, move |settings| settings.theme = mode);
}

/// Reads the persisted explorer grouping, defaulting to grouping by environment.
pub fn load_explorer_grouping() -> ExplorerGrouping {
    read_settings()
        .map(|settings| settings.explorer_grouping)
        .unwrap_or_default()
}

/// Writes the explorer grouping asynchronously on the blocking pool.
pub fn persist_explorer_grouping(grouping: ExplorerGrouping, cx: &App) {
    update_settings(cx, move |settings| settings.explorer_grouping = grouping);
}

/// Converts the stored page size into a query row limit (`None` means all rows).
fn sql_page_size_value(stored: Option<u32>) -> Option<usize> {
    match stored {
        None => DEFAULT_SQL_PAGE_SIZE,
        Some(0) => None,
        Some(rows) => Some(rows as usize),
    }
}

/// Converts a query row limit into its on-disk representation (`0` means all rows).
fn stored_sql_page_size(limit: Option<usize>) -> Option<u32> {
    match limit {
        None => Some(0),
        Some(rows) => Some(u32::try_from(rows).unwrap_or(u32::MAX)),
    }
}

/// Reads the persisted SQL page size, defaulting to [`DEFAULT_SQL_PAGE_SIZE`].
///
/// A stored `0` represents "All" and loads as `None`.
pub fn load_sql_page_size() -> Option<usize> {
    read_settings()
        .map(|settings| sql_page_size_value(settings.sql_page_size))
        .unwrap_or(DEFAULT_SQL_PAGE_SIZE)
}

/// Persists the SQL page size asynchronously on the blocking pool without touching other fields.
pub fn persist_sql_page_size(limit: Option<usize>, cx: &App) {
    let stored = stored_sql_page_size(limit);
    update_settings(cx, move |settings| settings.sql_page_size = stored);
}

/// Reads the persisted `Ctrl+Enter` SQL execution mode, defaulting to DataGrip-style selection.
pub fn load_sql_execution_mode() -> QueryExecutionMode {
    read_settings()
        .map(|settings| settings.sql_execution_mode)
        .unwrap_or_default()
}

/// Writes the SQL execution mode asynchronously on the blocking pool without touching other fields.
pub fn persist_sql_execution_mode(mode: QueryExecutionMode, cx: &App) {
    update_settings(cx, move |settings| settings.sql_execution_mode = mode);
}

/// The theme mode currently applied to the application.
pub fn current_mode(cx: &App) -> ThemeMode {
    Theme::global(cx).mode
}

/// The embedded Kestrel Soft Dark palette, parsed once on first use.
fn kestrel_dark_theme() -> Rc<ThemeConfig> {
    static THEME: OnceLock<ThemeConfig> = OnceLock::new();
    Rc::new(
        THEME
            .get_or_init(|| {
                let raw = include_str!("../assets/kestrel-dark.json");
                serde_json::from_str::<ThemeConfig>(raw)
                    .expect("the embedded Kestrel Dark theme must be valid")
            })
            .clone(),
    )
}

/// The Kestrel islands light palette, derived from the stock light theme.
///
/// Only the surface and border tokens that shape the islands shell are replaced, so the stock
/// syntax highlighting palette stays intact.
fn kestrel_light_theme(base: &ThemeConfig) -> Rc<ThemeConfig> {
    let mut theme = base.clone();
    theme.colors.title_bar = Some("#E9EBF0".into());
    theme.colors.title_bar_border = Some("#E9EBF0".into());
    theme.colors.status_bar = Some("#E9EBF0".into());
    theme.colors.status_bar_border = Some("#E9EBF0".into());
    theme.colors.background = Some("#FFFFFF".into());
    theme.colors.sidebar = Some("#FFFFFF".into());
    theme.colors.window_border = Some("#D0D4DC".into());
    theme.colors.border = Some("#E3E6EB".into());
    theme.colors.sidebar_border = Some("#E3E6EB".into());
    theme.colors.tab_bar = Some("#F5F6F8".into());
    theme.colors.muted_foreground = Some("#62666F".into());
    Rc::new(theme)
}

/// Installs Kestrel's custom palettes without changing the active mode.
fn install_custom_themes(cx: &mut App) {
    if !cx.has_global::<Theme>() {
        Theme::change(ThemeMode::Light, None, cx);
    }
    let current_light = Theme::global(cx).light_theme.clone();
    let light_theme = kestrel_light_theme(&current_light);
    let dark_theme = kestrel_dark_theme();
    let theme = Theme::global_mut(cx);
    theme.light_theme = light_theme;
    theme.dark_theme = dark_theme;
}

/// Applies the persisted theme at startup. A missing file applies the default mode.
pub fn restore_theme(cx: &mut App) {
    install_custom_themes(cx);
    let mode = load_theme_mode().unwrap_or_else(|| current_mode(cx));
    Theme::change(mode, None, cx);
}

/// Switches between light and dark and persists the new choice.
pub fn toggle_theme(window: &mut Window, cx: &mut App) {
    let next = if Theme::global(cx).is_dark() {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    };
    install_custom_themes(cx);
    Theme::change(next, Some(window), cx);
    persist_theme_mode(next, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip_as_lowercase_names() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let json = serde_json::to_string(&UiSettings {
                theme: mode,
                ..Default::default()
            })
            .unwrap();
            let back = parse_settings(&json).expect("settings parse");
            assert_eq!(back.theme, mode);
        }

        let dark = serde_json::to_value(UiSettings {
            theme: ThemeMode::Dark,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(dark["theme"], "dark");
    }

    #[test]
    fn explorer_grouping_roundtrips_and_defaults_by_environment() {
        for (grouping, name) in [
            (ExplorerGrouping::ByEnvironment, "by_environment"),
            (ExplorerGrouping::ByEnvAndKind, "by_env_and_kind"),
            (ExplorerGrouping::ByKind, "by_kind"),
        ] {
            let json = serde_json::to_string(&UiSettings {
                explorer_grouping: grouping,
                ..Default::default()
            })
            .unwrap();
            let back = parse_settings(&json).expect("settings parse");
            assert_eq!(back.explorer_grouping, grouping);
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(value["explorer_grouping"], name);
        }

        let legacy = parse_settings(r#"{"theme":"dark"}"#).expect("legacy settings parse");
        assert_eq!(legacy.theme, ThemeMode::Dark);
        assert_eq!(legacy.explorer_grouping, ExplorerGrouping::ByEnvironment);
        assert_eq!(
            UiSettings::default().explorer_grouping,
            ExplorerGrouping::ByEnvironment
        );
    }

    #[test]
    fn missing_theme_field_falls_back_to_light() {
        let settings = parse_settings("{}").expect("empty settings parse");
        assert_eq!(settings.theme, ThemeMode::Light);
        assert_eq!(settings.explorer_grouping, ExplorerGrouping::ByEnvironment);
        assert_eq!(UiSettings::default().theme, ThemeMode::Light);
    }

    #[test]
    fn sql_page_size_roundtrips_including_all() {
        let settled = UiSettings {
            sql_page_size: Some(500),
            ..Default::default()
        };
        let json = serde_json::to_string(&settled).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["sql_page_size"], 500);
        let back = parse_settings(&json).expect("settings parse");
        assert_eq!(back.sql_page_size, Some(500));
        assert_eq!(sql_page_size_value(back.sql_page_size), Some(500));
        assert_eq!(stored_sql_page_size(Some(500)), Some(500));

        let all = UiSettings {
            sql_page_size: stored_sql_page_size(None),
            ..Default::default()
        };
        let json = serde_json::to_string(&all).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["sql_page_size"], 0);
        let back = parse_settings(&json).expect("all settings parse");
        assert_eq!(back.sql_page_size, Some(0));
        assert_eq!(sql_page_size_value(back.sql_page_size), None);
        assert_eq!(stored_sql_page_size(None), Some(0));
    }

    #[test]
    fn legacy_settings_without_sql_page_size_use_the_default() {
        let legacy = parse_settings(r#"{"theme":"dark","explorer_grouping":"by_kind"}"#)
            .expect("legacy settings parse");
        assert_eq!(legacy.sql_page_size, None);
        assert_eq!(DEFAULT_SQL_PAGE_SIZE, Some(500));
        assert_eq!(sql_page_size_value(legacy.sql_page_size), Some(500));

        let omitted = serde_json::to_value(UiSettings::default()).unwrap();
        assert!(
            omitted.get("sql_page_size").is_none(),
            "an unset page size is not serialized: {omitted}"
        );

        // Persisting only the page size keeps the theme and explorer grouping intact.
        let existing = UiSettings {
            theme: ThemeMode::Dark,
            explorer_grouping: ExplorerGrouping::ByKind,
            sql_page_size: stored_sql_page_size(Some(250)),
            ..Default::default()
        };
        let roundtrip = parse_settings(&serde_json::to_string(&existing).unwrap())
            .expect("updated settings parse");
        assert_eq!(roundtrip.theme, ThemeMode::Dark);
        assert_eq!(roundtrip.explorer_grouping, ExplorerGrouping::ByKind);
        assert_eq!(sql_page_size_value(roundtrip.sql_page_size), Some(250));
        assert_eq!(
            roundtrip.sql_execution_mode,
            QueryExecutionMode::SmallestSubqueryOrStatement
        );
    }

    #[test]
    fn sql_execution_mode_roundtrips_as_snake_case() {
        for (mode, name) in [
            (
                QueryExecutionMode::SmallestSubqueryOrStatement,
                "smallest_subquery_or_statement",
            ),
            (QueryExecutionMode::Statement, "statement"),
            (QueryExecutionMode::WholeScript, "whole_script"),
        ] {
            let json = serde_json::to_string(&UiSettings {
                sql_execution_mode: mode,
                ..Default::default()
            })
            .unwrap();
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(value["sql_execution_mode"], name);
            let back = parse_settings(&json).expect("settings parse");
            assert_eq!(back.sql_execution_mode, mode);
        }
    }

    #[test]
    fn legacy_settings_without_sql_execution_mode_default_to_the_caret_mode() {
        let legacy = parse_settings(r#"{"theme":"dark","explorer_grouping":"by_kind"}"#)
            .expect("legacy settings parse");
        assert_eq!(
            legacy.sql_execution_mode,
            QueryExecutionMode::SmallestSubqueryOrStatement
        );
        assert_eq!(
            UiSettings::default().sql_execution_mode,
            QueryExecutionMode::SmallestSubqueryOrStatement
        );
    }

    #[test]
    fn invalid_settings_are_ignored() {
        assert!(parse_settings("not json").is_none());
        assert!(parse_settings(r#"{"theme":"sepia"}"#).is_none());
        assert!(parse_settings(r#"{"explorer_grouping":"by_folder"}"#).is_none());
    }

    #[test]
    fn kestrel_dark_theme_parses_with_a_soft_background() {
        let theme = kestrel_dark_theme();
        assert_eq!(theme.mode, ThemeMode::Dark);
        assert_eq!(theme.name.as_ref(), "Kestrel Dark");
        let background = theme
            .colors
            .background
            .as_deref()
            .expect("the dark theme declares a background");
        assert_ne!(background.to_ascii_lowercase(), "#0a0a0a");
        assert_eq!(background.to_ascii_lowercase(), "#1b1e26");
        let highlight = theme.highlight.as_ref().expect("the dark theme has syntax");
        assert!(highlight.editor_background.is_some());
        assert!(highlight.editor_foreground.is_some());
        assert!(
            highlight.syntax.keyword.is_some(),
            "the syntax palette includes keywords"
        );
    }

    #[gpui_kit::test]
    fn islands_palettes_separate_the_chrome_and_keep_the_light_syntax(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let stock_light = gpui_kit::component::ThemeRegistry::global(cx)
                .default_light_theme()
                .clone();
            let dark = kestrel_dark_theme();
            let light = kestrel_light_theme(&stock_light);

            for (name, theme) in [("dark", &dark), ("light", &light)] {
                let background = theme
                    .colors
                    .background
                    .as_deref()
                    .unwrap_or_else(|| panic!("the {name} theme declares a background"));
                let title_bar =
                    theme.colors.title_bar.as_deref().unwrap_or_else(|| {
                        panic!("the {name} theme declares a title bar background")
                    });
                let status_bar =
                    theme.colors.status_bar.as_deref().unwrap_or_else(|| {
                        panic!("the {name} theme declares a status bar background")
                    });
                let sidebar =
                    theme.colors.sidebar.as_deref().unwrap_or_else(|| {
                        panic!("the {name} theme declares a sidebar background")
                    });

                assert_ne!(
                    title_bar, background,
                    "{name}: title bar must contrast with the canvas"
                );
                assert_eq!(
                    title_bar, status_bar,
                    "{name}: title and status bars share the chrome"
                );
                assert_eq!(
                    sidebar, background,
                    "{name}: the sidebar island matches the surface"
                );
            }

            assert_eq!(light.mode, ThemeMode::Light);
            assert_eq!(light.name, stock_light.name);
            assert_eq!(
                light.highlight, stock_light.highlight,
                "deriving the light islands palette must preserve the stock syntax palette"
            );
            assert!(light.highlight.is_some());
        });
    }
}
