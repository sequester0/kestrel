//! Theme selection and persistence.
//!
//! Kestrel ships five built-in themes and also discovers user-created themes in
//! `<config_dir>/themes/*.json`. The active theme and mode are stored in `ui_settings.json` next to
//! `profiles.json`, inside the platform configuration directory, and written from a blocking worker
//! so the UI never touches the filesystem while rendering.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;

use gpui_kit::component::{Theme, ThemeConfig, ThemeMode, ThemeRegistry};
use gpui_kit::{App, Global, Window};
use kestrel_core::{CoreError, CoreResult};
use serde::{Deserialize, Serialize};

use crate::explorer::ExplorerGrouping;
use crate::panels::sql_execution::QueryExecutionMode;
use crate::runtime;

const SETTINGS_FILE: &str = "ui_settings.json";
const MAX_THEME_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_THEME_FILES: usize = 64;
const CUSTOM_THEME_PREFIX: &str = "custom-";

/// Stable identifier for the default dark theme.
pub const KESTREL_DARK_ID: &str = "kestrel-dark";
/// Stable identifier for the neutral midnight dark theme.
pub const KESTREL_MIDNIGHT_ID: &str = "kestrel-midnight";
/// Stable identifier for the Kestrel light theme.
pub const KESTREL_LIGHT_ID: &str = "kestrel-light";
/// Stable identifier for the Tokyo Night dark theme.
pub const TOKYO_NIGHT_ID: &str = "tokyo-night";
/// Stable identifier for the Catppuccin Mocha dark theme.
pub const CATPPUCCIN_MOCHA_ID: &str = "catppuccin-mocha";

const KESTREL_DARK_SWATCHES: [&str; 3] = ["#0F1117", "#1B1E26", "#5E9BFF"];
const KESTREL_LIGHT_SWATCHES: [&str; 3] = ["#E9EBF0", "#FFFFFF", "#171717"];

/// A theme available in the picker, either built in or loaded from the user's themes folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeEntry {
    /// Stable ID used for persistence and lookups. Custom themes use their file stem.
    pub id: String,
    /// Display name shown in the theme picker.
    pub name: String,
    /// Light or dark appearance.
    pub mode: ThemeMode,
    /// Whether the theme was loaded from the user's themes folder.
    pub is_custom: bool,
    /// Preview colors `[canvas, surface, accent]` as hex strings.
    pub swatches: [String; 3],
}

struct BuiltinTheme {
    id: &'static str,
    name: &'static str,
    mode: ThemeMode,
    swatches: [&'static str; 3],
}

const BUILTIN_THEMES: [BuiltinTheme; 5] = [
    BuiltinTheme {
        id: KESTREL_DARK_ID,
        name: "Kestrel Dark",
        mode: ThemeMode::Dark,
        swatches: KESTREL_DARK_SWATCHES,
    },
    BuiltinTheme {
        id: KESTREL_MIDNIGHT_ID,
        name: "Kestrel Midnight",
        mode: ThemeMode::Dark,
        swatches: ["#09090B", "#111114", "#38BDF8"],
    },
    BuiltinTheme {
        id: KESTREL_LIGHT_ID,
        name: "Kestrel Light",
        mode: ThemeMode::Light,
        swatches: KESTREL_LIGHT_SWATCHES,
    },
    BuiltinTheme {
        id: TOKYO_NIGHT_ID,
        name: "Tokyo Night",
        mode: ThemeMode::Dark,
        swatches: ["#16161E", "#1A1B26", "#7AA2F7"],
    },
    BuiltinTheme {
        id: CATPPUCCIN_MOCHA_ID,
        name: "Catppuccin Mocha",
        mode: ThemeMode::Dark,
        swatches: ["#11111B", "#1E1E2E", "#89B4FA"],
    },
];

fn builtin_theme(id: &str) -> Option<&'static BuiltinTheme> {
    BUILTIN_THEMES.iter().find(|theme| theme.id == id)
}

/// On-disk UI preferences.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSettings {
    #[serde(default)]
    pub theme: ThemeMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_dark_theme_id: Option<String>,
    #[serde(default)]
    pub explorer_grouping: ExplorerGrouping,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_page_size: Option<u32>,
    #[serde(default)]
    pub sql_execution_mode: QueryExecutionMode,
    #[serde(default)]
    pub disable_update_checks: bool,
}

/// Default SQL page size (rows per query) when no preference has been persisted.
pub const DEFAULT_SQL_PAGE_SIZE: Option<usize> = Some(500);

#[derive(Debug, Clone)]
struct ActiveThemeState {
    active_id: String,
    last_dark_id: String,
}

impl Default for ActiveThemeState {
    fn default() -> Self {
        Self {
            active_id: KESTREL_LIGHT_ID.to_string(),
            last_dark_id: KESTREL_DARK_ID.to_string(),
        }
    }
}

impl Global for ActiveThemeState {}

/// The app's configuration directory. Unit tests get none, so they never touch the real settings.
fn config_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    directories::ProjectDirs::from("dev", "kestrel", "kestrel")
        .map(|project_dirs| project_dirs.config_dir().to_path_buf())
}

/// The user's custom themes directory: `<config_dir>/themes`.
pub fn themes_dir() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("themes"))
}

fn settings_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join(SETTINGS_FILE))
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

/// Reads whether automatic update checks are disabled, defaulting to enabled.
pub fn load_disable_update_checks() -> bool {
    read_settings()
        .map(|settings| settings.disable_update_checks)
        .unwrap_or(false)
}

/// Writes whether automatic update checks are disabled without touching other fields.
pub fn persist_disable_update_checks(disabled: bool, cx: &App) {
    update_settings(cx, move |settings| {
        settings.disable_update_checks = disabled
    });
}

/// The theme mode currently applied to the application.
pub fn current_mode(cx: &App) -> ThemeMode {
    Theme::global(cx).mode
}

/// The active theme ID, used to mark the current entry in the theme picker.
pub fn active_theme_id(cx: &App) -> String {
    cx.try_global::<ActiveThemeState>()
        .map(|state| state.active_id.clone())
        .unwrap_or_else(|| KESTREL_LIGHT_ID.to_string())
}

fn active_state(cx: &App) -> ActiveThemeState {
    cx.try_global::<ActiveThemeState>()
        .cloned()
        .unwrap_or_default()
}

fn ensure_active_state(cx: &mut App) {
    if !cx.has_global::<ActiveThemeState>() {
        let active_id = if cx.has_global::<Theme>() && Theme::global(cx).is_dark() {
            KESTREL_DARK_ID
        } else {
            KESTREL_LIGHT_ID
        };
        cx.set_global(ActiveThemeState {
            active_id: active_id.to_string(),
            last_dark_id: KESTREL_DARK_ID.to_string(),
        });
    }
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

fn embedded_theme(
    raw: &'static str,
    cell: &'static OnceLock<ThemeConfig>,
    name: &str,
) -> Rc<ThemeConfig> {
    Rc::new(
        cell.get_or_init(|| {
            serde_json::from_str::<ThemeConfig>(raw)
                .unwrap_or_else(|error| panic!("the embedded {name} theme must be valid: {error}"))
        })
        .clone(),
    )
}

fn kestrel_midnight_theme() -> Rc<ThemeConfig> {
    static THEME: OnceLock<ThemeConfig> = OnceLock::new();
    embedded_theme(
        include_str!("../assets/kestrel-midnight.json"),
        &THEME,
        "Kestrel Midnight",
    )
}

fn tokyo_night_theme() -> Rc<ThemeConfig> {
    static THEME: OnceLock<ThemeConfig> = OnceLock::new();
    embedded_theme(
        include_str!("../assets/tokyo-night.json"),
        &THEME,
        "Tokyo Night",
    )
}

fn catppuccin_mocha_theme() -> Rc<ThemeConfig> {
    static THEME: OnceLock<ThemeConfig> = OnceLock::new();
    embedded_theme(
        include_str!("../assets/catppuccin-mocha.json"),
        &THEME,
        "Catppuccin Mocha",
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

fn builtin_kestrel_light_theme(cx: &App) -> Rc<ThemeConfig> {
    let stock = if cx.has_global::<ThemeRegistry>() {
        ThemeRegistry::global(cx).default_light_theme().clone()
    } else {
        kestrel_dark_theme()
    };
    let mut config = (*kestrel_light_theme(stock.as_ref())).clone();
    config.name = "Kestrel Light".into();
    Rc::new(config)
}

fn builtin_theme_config(id: &str, cx: &App) -> Option<Rc<ThemeConfig>> {
    match id {
        KESTREL_DARK_ID => Some(kestrel_dark_theme()),
        KESTREL_MIDNIGHT_ID => Some(kestrel_midnight_theme()),
        KESTREL_LIGHT_ID => Some(builtin_kestrel_light_theme(cx)),
        TOKYO_NIGHT_ID => Some(tokyo_night_theme()),
        CATPPUCCIN_MOCHA_ID => Some(catppuccin_mocha_theme()),
        _ => None,
    }
}

fn base_config_for_mode(mode: ThemeMode, cx: &App) -> Rc<ThemeConfig> {
    if mode.is_dark() {
        kestrel_dark_theme()
    } else {
        builtin_kestrel_light_theme(cx)
    }
}

fn read_theme_file(path: &Path) -> CoreResult<String> {
    let metadata = std::fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(CoreError::InvalidConfig(format!(
            "`{}` is not a file",
            path.display()
        )));
    }
    if metadata.len() > MAX_THEME_FILE_BYTES {
        return Err(CoreError::InvalidConfig(format!(
            "theme file `{}` is larger than {MAX_THEME_FILE_BYTES} bytes",
            path.display()
        )));
    }
    let raw = std::fs::read_to_string(path)?;
    if raw.len() as u64 > MAX_THEME_FILE_BYTES {
        return Err(CoreError::InvalidConfig(format!(
            "theme file `{}` is larger than {MAX_THEME_FILE_BYTES} bytes",
            path.display()
        )));
    }
    Ok(raw)
}

fn parse_theme_document(raw: &str) -> CoreResult<(serde_json::Value, ThemeConfig)> {
    let value: serde_json::Value = serde_json::from_str(raw)?;
    if !value.is_object() {
        return Err(CoreError::InvalidConfig(
            "theme JSON must be an object".to_string(),
        ));
    }
    let config: ThemeConfig = serde_json::from_value(value.clone())?;
    if config.name.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "theme requires a non-empty name".to_string(),
        ));
    }
    Ok((value, config))
}

fn merge_theme_json(base: &mut serde_json::Value, overlay: serde_json::Value) {
    match (base, overlay) {
        (serde_json::Value::Object(base_map), serde_json::Value::Object(overlay_map)) => {
            for (key, value) in overlay_map {
                match base_map.get_mut(&key) {
                    Some(existing) => merge_theme_json(existing, value),
                    None => {
                        base_map.insert(key, value);
                    }
                }
            }
        }
        (base_value, overlay_value) => *base_value = overlay_value,
    }
}

fn theme_files_in(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
        {
            paths.push(path);
        }
    }
    paths.sort();
    if paths.len() > MAX_THEME_FILES {
        tracing::warn!(
            directory = %dir.display(),
            files = paths.len(),
            limit = MAX_THEME_FILES,
            "custom theme directory has more files than supported; ignoring the rest"
        );
        paths.truncate(MAX_THEME_FILES);
    }
    Ok(paths)
}

fn swatches_for(
    mode: ThemeMode,
    colors: Option<&serde_json::Map<String, serde_json::Value>>,
) -> [String; 3] {
    let base = if mode.is_dark() {
        KESTREL_DARK_SWATCHES
    } else {
        KESTREL_LIGHT_SWATCHES
    };
    let pick = |keys: &[&str], fallback: &str| {
        colors
            .and_then(|map| {
                keys.iter().find_map(|key| {
                    map.get(*key)
                        .and_then(serde_json::Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                })
            })
            .unwrap_or(fallback)
            .to_string()
    };
    [
        pick(&["title_bar.background"], base[0]),
        pick(&["background"], base[1]),
        pick(&["link", "accent.background", "ring"], base[2]),
    ]
}

fn custom_theme_entry(path: &Path, id: &str) -> CoreResult<ThemeEntry> {
    let raw = read_theme_file(path)?;
    let (value, config) = parse_theme_document(&raw)?;
    let colors = value.get("colors").and_then(serde_json::Value::as_object);
    Ok(ThemeEntry {
        id: id.to_string(),
        name: config.name.to_string(),
        mode: config.mode,
        is_custom: true,
        swatches: swatches_for(config.mode, colors),
    })
}

fn list_themes_in(dir: Option<&Path>) -> Vec<ThemeEntry> {
    let mut entries: Vec<ThemeEntry> = BUILTIN_THEMES
        .iter()
        .map(|theme| ThemeEntry {
            id: theme.id.to_string(),
            name: theme.name.to_string(),
            mode: theme.mode,
            is_custom: false,
            swatches: theme.swatches.map(|swatch| swatch.to_string()),
        })
        .collect();
    let Some(dir) = dir else {
        return entries;
    };
    let files = match theme_files_in(dir) {
        Ok(files) => files,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return entries,
        Err(error) => {
            tracing::warn!(
                directory = %dir.display(),
                %error,
                "could not read custom themes directory"
            );
            return entries;
        }
    };
    let mut custom = Vec::new();
    for path in files {
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            tracing::warn!(
                path = %path.display(),
                "skipping custom theme with a non-UTF-8 filename"
            );
            continue;
        };
        if id.is_empty() || builtin_theme(id).is_some() {
            tracing::warn!(
                path = %path.display(),
                id,
                "skipping custom theme with a reserved or empty id"
            );
            continue;
        }
        match custom_theme_entry(&path, id) {
            Ok(entry) => custom.push(entry),
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "skipping invalid custom theme file"
                );
            }
        }
    }
    custom.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.id.cmp(&right.id))
    });
    entries.extend(custom);
    entries
}

/// Lists all built-in themes followed by valid user themes sorted by display name.
pub fn list_themes() -> Vec<ThemeEntry> {
    let dir = themes_dir();
    list_themes_in(dir.as_deref())
}

fn load_custom_theme_config(path: &Path, cx: &App) -> CoreResult<ThemeConfig> {
    let raw = read_theme_file(path)?;
    let (overlay, metadata) = parse_theme_document(&raw)?;
    let mut merged = serde_json::to_value(&*base_config_for_mode(metadata.mode, cx))?;
    merge_theme_json(&mut merged, overlay);
    let config: ThemeConfig = serde_json::from_value(merged)?;
    Ok(config)
}

fn find_custom_theme_path(dir: &Path, id: &str) -> CoreResult<Option<PathBuf>> {
    if id.is_empty() || id == "." || id == ".." || id.contains('/') || id.contains('\\') {
        return Ok(None);
    }
    let files = match theme_files_in(dir) {
        Ok(files) => files,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    Ok(files
        .into_iter()
        .find(|path| path.file_stem().and_then(|stem| stem.to_str()) == Some(id)))
}

fn load_theme_config(id: &str, cx: &App) -> CoreResult<ThemeConfig> {
    if let Some(config) = builtin_theme_config(id, cx) {
        return Ok((*config).clone());
    }
    let dir = themes_dir().ok_or(CoreError::ConfigDirUnavailable)?;
    let path = find_custom_theme_path(&dir, id)?
        .ok_or_else(|| CoreError::InvalidConfig(format!("theme `{id}` is not installed")))?;
    load_custom_theme_config(&path, cx)
}

/// Installs Kestrel's built-in light and dark palettes without changing the active mode.
fn install_builtin_themes(cx: &mut App) {
    if !cx.has_global::<Theme>() {
        Theme::change(ThemeMode::Light, None, cx);
    }
    let light_theme = builtin_kestrel_light_theme(cx);
    let dark_theme = kestrel_dark_theme();
    let theme = Theme::global_mut(cx);
    theme.light_theme = light_theme;
    theme.dark_theme = dark_theme;
}

fn apply_theme_with_persistence(
    id: &str,
    _window: Option<&mut Window>,
    cx: &mut App,
    persist: bool,
) -> bool {
    let config = match load_theme_config(id, cx) {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(theme = id, %error, "could not load theme");
            return false;
        }
    };
    let mode = config.mode;
    let config = Rc::new(config);
    Theme::update(cx, |theme| theme.apply_config(&config));
    ensure_active_state(cx);
    {
        let state = cx.global_mut::<ActiveThemeState>();
        state.active_id = id.to_string();
        if mode.is_dark() {
            state.last_dark_id = id.to_string();
        }
    }
    if persist {
        let id = id.to_string();
        update_settings(cx, move |settings| {
            settings.theme = mode;
            settings.theme_id = Some(id.clone());
            if mode.is_dark() {
                settings.last_dark_theme_id = Some(id);
            }
        });
    }
    true
}

/// Applies a built-in or custom theme by ID, updates the active theme state, and persists it.
pub fn apply_theme(id: &str, window: Option<&mut Window>, cx: &mut App) -> bool {
    apply_theme_with_persistence(id, window, cx, true)
}

/// Applies the persisted theme at startup. A missing file applies the default mode.
pub fn restore_theme(cx: &mut App) {
    install_builtin_themes(cx);
    let settings = read_settings().unwrap_or_default();
    let last_dark = settings
        .last_dark_theme_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or(KESTREL_DARK_ID)
        .to_string();
    cx.set_global(ActiveThemeState {
        active_id: KESTREL_LIGHT_ID.to_string(),
        last_dark_id: last_dark.clone(),
    });
    let mode = settings.theme;
    let preferred = settings
        .theme_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if mode.is_dark() {
                last_dark.clone()
            } else {
                KESTREL_LIGHT_ID.to_string()
            }
        });
    if apply_theme_with_persistence(&preferred, None, cx, false) {
        return;
    }
    let fallback = if mode.is_dark() {
        last_dark.as_str()
    } else {
        KESTREL_LIGHT_ID
    };
    if !apply_theme_with_persistence(fallback, None, cx, false) {
        let _ = apply_theme_with_persistence(KESTREL_DARK_ID, None, cx, false);
    }
}

/// Toggles between Kestrel Light and the last active dark theme (Kestrel Dark by default).
pub fn toggle_theme(window: &mut Window, cx: &mut App) {
    if current_mode(cx).is_dark() {
        let _ = apply_theme(KESTREL_LIGHT_ID, Some(window), cx);
        return;
    }
    let state = active_state(cx);
    let last_dark = if state.last_dark_id.trim().is_empty() {
        KESTREL_DARK_ID.to_string()
    } else {
        state.last_dark_id
    };
    if !apply_theme(&last_dark, Some(&mut *window), cx) {
        let _ = apply_theme(KESTREL_DARK_ID, Some(window), cx);
    }
}

fn slugify_theme_name(name: &str) -> String {
    let mut slug = String::new();
    let mut pending_separator = false;
    for character in name.trim().chars() {
        if character.is_ascii_alphanumeric() {
            if pending_separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(character.to_ascii_lowercase());
            pending_separator = false;
        } else {
            pending_separator = true;
        }
    }
    if slug.len() > 48 {
        slug.truncate(48);
        while slug.ends_with('-') {
            slug.pop();
        }
    }
    if slug.is_empty() {
        "theme".to_string()
    } else {
        slug
    }
}

fn import_theme_into_dir(src: &Path, dir: &Path) -> CoreResult<ThemeEntry> {
    let raw = read_theme_file(src)?;
    let (value, config) = parse_theme_document(&raw)?;
    let slug = slugify_theme_name(config.name.as_ref());
    let file_name = format!("{CUSTOM_THEME_PREFIX}{slug}.json");
    let id = format!("{CUSTOM_THEME_PREFIX}{slug}");
    std::fs::create_dir_all(dir)?;
    let destination = dir.join(file_name);
    std::fs::write(&destination, raw.as_bytes())?;
    let colors = value.get("colors").and_then(serde_json::Value::as_object);
    Ok(ThemeEntry {
        id,
        name: config.name.to_string(),
        mode: config.mode,
        is_custom: true,
        swatches: swatches_for(config.mode, colors),
    })
}

/// Validates and copies a theme JSON file into the user's themes folder.
pub fn import_theme_from_path(src: &Path) -> CoreResult<ThemeEntry> {
    let dir = themes_dir().ok_or(CoreError::ConfigDirUnavailable)?;
    import_theme_into_dir(src, &dir)
}

/// Serializes the currently active theme configuration as pretty JSON.
pub fn export_active_theme_json(cx: &App) -> CoreResult<String> {
    let id = active_theme_id(cx);
    let config = load_theme_config(&id, cx)?;
    Ok(serde_json::to_string_pretty(&config)?)
}

/// Ensures the themes folder exists and opens it in the platform file manager.
pub fn open_themes_folder() -> CoreResult<PathBuf> {
    let dir = themes_dir().ok_or(CoreError::ConfigDirUnavailable)?;
    std::fs::create_dir_all(&dir)?;
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer").arg(&dir).status()?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(&dir).status()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(&dir).status()?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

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
    fn legacy_settings_without_disable_update_checks_enable_auto_checks() {
        let legacy = parse_settings(r#"{"theme":"dark","explorer_grouping":"by_kind"}"#)
            .expect("legacy settings parse");
        assert!(!legacy.disable_update_checks);
        assert!(!UiSettings::default().disable_update_checks);

        let disabled = UiSettings {
            disable_update_checks: true,
            ..Default::default()
        };
        let json = serde_json::to_string(&disabled).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["disable_update_checks"], true);
        let back = parse_settings(&json).expect("disabled update checks parse");
        assert!(back.disable_update_checks);
    }

    #[test]
    fn invalid_settings_are_ignored() {
        assert!(parse_settings("not json").is_none());
        assert!(parse_settings(r#"{"theme":"sepia"}"#).is_none());
        assert!(parse_settings(r#"{"explorer_grouping":"by_folder"}"#).is_none());
    }

    #[test]
    fn theme_settings_roundtrip_and_legacy_compatibility() {
        let settings = UiSettings {
            theme: ThemeMode::Dark,
            theme_id: Some("tokyo-night".to_string()),
            last_dark_theme_id: Some("custom-sunset".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["theme_id"], "tokyo-night");
        assert_eq!(value["last_dark_theme_id"], "custom-sunset");
        let back = parse_settings(&json).expect("settings parse");
        assert_eq!(back.theme, ThemeMode::Dark);
        assert_eq!(back.theme_id.as_deref(), Some("tokyo-night"));
        assert_eq!(back.last_dark_theme_id.as_deref(), Some("custom-sunset"));

        let legacy_dark = parse_settings(r#"{"theme":"dark"}"#).expect("legacy dark parse");
        assert_eq!(legacy_dark.theme, ThemeMode::Dark);
        assert_eq!(legacy_dark.theme_id, None);
        assert_eq!(legacy_dark.last_dark_theme_id, None);

        let legacy_light = parse_settings(r#"{"theme":"light"}"#).expect("legacy light parse");
        assert_eq!(legacy_light.theme, ThemeMode::Light);
        assert_eq!(legacy_light.theme_id, None);
        assert_eq!(legacy_light.last_dark_theme_id, None);

        let omitted = serde_json::to_value(UiSettings::default()).unwrap();
        assert!(omitted.get("theme_id").is_none());
        assert!(omitted.get("last_dark_theme_id").is_none());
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

    #[test]
    fn builtin_themes_have_stable_ids_names_and_modes() {
        let entries = list_themes_in(None);
        assert_eq!(entries.len(), 5);
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            [
                KESTREL_DARK_ID,
                KESTREL_MIDNIGHT_ID,
                KESTREL_LIGHT_ID,
                TOKYO_NIGHT_ID,
                CATPPUCCIN_MOCHA_ID,
            ]
        );
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            [
                "Kestrel Dark",
                "Kestrel Midnight",
                "Kestrel Light",
                "Tokyo Night",
                "Catppuccin Mocha",
            ]
        );
        assert_eq!(
            entries.iter().map(|entry| entry.mode).collect::<Vec<_>>(),
            [
                ThemeMode::Dark,
                ThemeMode::Dark,
                ThemeMode::Light,
                ThemeMode::Dark,
                ThemeMode::Dark,
            ]
        );
        assert!(entries.iter().all(|entry| !entry.is_custom));
        assert!(entries.iter().all(|entry| !entry.name.trim().is_empty()));
        assert!(entries.iter().all(|entry| entry.swatches.len() == 3));
    }

    #[gpui_kit::test]
    fn all_builtin_themes_parse_with_valid_names_and_expected_modes(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            for entry in list_themes_in(None) {
                let config = load_theme_config(&entry.id, cx)
                    .unwrap_or_else(|error| panic!("{} must parse: {error}", entry.id));
                assert_eq!(config.mode, entry.mode, "{}", entry.id);
                assert!(!config.name.trim().is_empty(), "{}", entry.id);
                assert_eq!(config.name.trim(), entry.name, "{}", entry.id);
                assert!(config.colors.background.is_some(), "{}", entry.id);
                let highlight = config
                    .highlight
                    .as_ref()
                    .unwrap_or_else(|| panic!("{} must declare syntax colors", entry.id));
                assert!(highlight.editor_background.is_some(), "{}", entry.id);
                assert!(highlight.syntax.keyword.is_some(), "{}", entry.id);

                match entry.id.as_str() {
                    KESTREL_DARK_ID => {
                        assert_eq!(config.colors.background.as_deref(), Some("#1B1E26"));
                    }
                    KESTREL_MIDNIGHT_ID => {
                        assert_eq!(config.colors.title_bar.as_deref(), Some("#09090B"));
                        assert_eq!(config.colors.status_bar.as_deref(), Some("#09090B"));
                        assert_eq!(config.colors.background.as_deref(), Some("#111114"));
                        assert_eq!(config.colors.sidebar.as_deref(), Some("#111114"));
                        assert_eq!(config.colors.border.as_deref(), Some("#222228"));
                        assert_eq!(config.colors.window_border.as_deref(), Some("#27272E"));
                        assert_eq!(config.colors.tab_bar.as_deref(), Some("#0D0D10"));
                        assert_eq!(config.colors.muted.as_deref(), Some("#18181C"));
                        assert_eq!(config.colors.muted_foreground.as_deref(), Some("#94A3B8"));
                        assert_eq!(config.colors.accent.as_deref(), Some("#23262F"));
                        assert_eq!(config.colors.accent_foreground.as_deref(), Some("#F4F4F5"));
                        assert_ne!(config.colors.accent, config.colors.link);
                        assert_eq!(config.colors.link.as_deref(), Some("#38BDF8"));
                        assert_eq!(config.colors.ring.as_deref(), Some("#38BDF8"));
                        assert_eq!(config.colors.foreground.as_deref(), Some("#F4F4F5"));
                    }
                    KESTREL_LIGHT_ID => {
                        assert_eq!(config.colors.title_bar.as_deref(), Some("#E9EBF0"));
                        assert_eq!(config.colors.background.as_deref(), Some("#FFFFFF"));
                    }
                    TOKYO_NIGHT_ID => {
                        assert_eq!(config.colors.title_bar.as_deref(), Some("#16161E"));
                        assert_eq!(config.colors.status_bar.as_deref(), Some("#16161E"));
                        assert_eq!(config.colors.background.as_deref(), Some("#1A1B26"));
                        assert_eq!(config.colors.sidebar.as_deref(), Some("#1A1B26"));
                        assert_eq!(config.colors.border.as_deref(), Some("#292E42"));
                        assert_eq!(config.colors.window_border.as_deref(), Some("#343B58"));
                        assert_eq!(config.colors.tab_bar.as_deref(), Some("#16161E"));
                        assert_eq!(config.colors.muted.as_deref(), Some("#24283B"));
                        assert_eq!(config.colors.muted_foreground.as_deref(), Some("#787C99"));
                        assert_eq!(config.colors.accent.as_deref(), Some("#2E3554"));
                        assert_eq!(config.colors.accent_foreground.as_deref(), Some("#E0E6FF"));
                        assert_ne!(config.colors.accent, config.colors.link);
                        assert_eq!(config.colors.link.as_deref(), Some("#7AA2F7"));
                        assert_eq!(config.colors.ring.as_deref(), Some("#7AA2F7"));
                        assert_eq!(config.colors.foreground.as_deref(), Some("#C0CAF5"));
                    }
                    CATPPUCCIN_MOCHA_ID => {
                        assert_eq!(config.colors.title_bar.as_deref(), Some("#11111B"));
                        assert_eq!(config.colors.status_bar.as_deref(), Some("#11111B"));
                        assert_eq!(config.colors.background.as_deref(), Some("#1E1E2E"));
                        assert_eq!(config.colors.sidebar.as_deref(), Some("#1E1E2E"));
                        assert_eq!(config.colors.border.as_deref(), Some("#313244"));
                        assert_eq!(config.colors.window_border.as_deref(), Some("#45475A"));
                        assert_eq!(config.colors.tab_bar.as_deref(), Some("#181825"));
                        assert_eq!(config.colors.muted.as_deref(), Some("#262637"));
                        assert_eq!(config.colors.muted_foreground.as_deref(), Some("#A6ADC8"));
                        assert_eq!(config.colors.accent.as_deref(), Some("#36384F"));
                        assert_eq!(config.colors.accent_foreground.as_deref(), Some("#E6ECFF"));
                        assert_ne!(config.colors.accent, config.colors.link);
                        assert_eq!(config.colors.link.as_deref(), Some("#89B4FA"));
                        assert_eq!(config.colors.ring.as_deref(), Some("#89B4FA"));
                        assert_eq!(config.colors.foreground.as_deref(), Some("#CDD6F4"));
                    }
                    other => panic!("unexpected built-in theme id: {other}"),
                }
            }
        });
    }

    #[gpui_kit::test]
    fn custom_themes_load_full_and_partial_json_and_skip_invalid_files(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempdir().expect("temp dir");
        let full_theme = serde_json::to_value(&*kestrel_dark_theme()).expect("dark theme JSON");
        let mut full_theme = full_theme;
        full_theme["name"] = "Full Custom".into();
        full_theme["colors"]["background"] = "#202020".into();
        std::fs::write(
            dir.path().join("full.json"),
            serde_json::to_string_pretty(&full_theme).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("partial.json"),
            r##"{"name":"Partial Custom","mode":"dark","colors":{"background":"#101010","foreground":"#EAEAEA","title_bar.background":"#050505"}}"##,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("partial-light.json"),
            r##"{"name":"Partial Light","mode":"light","colors":{"background":"#FAFAFA"}}"##,
        )
        .unwrap();
        std::fs::write(dir.path().join("invalid.json"), "{ not json").unwrap();
        std::fs::write(
            dir.path().join("ignored.txt"),
            r##"{"name":"Ignored","mode":"dark","colors":{}}"##,
        )
        .unwrap();
        let oversized = format!(
            r#"{{"name":"Oversized","mode":"dark","colors":{{}},"pad":"{}"}}"#,
            "x".repeat(MAX_THEME_FILE_BYTES as usize)
        );
        std::fs::write(dir.path().join("oversized.json"), oversized).unwrap();

        let entries = list_themes_in(Some(dir.path()));
        let custom: Vec<_> = entries.iter().filter(|entry| entry.is_custom).collect();
        assert_eq!(custom.len(), 3);
        assert_eq!(
            custom
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["Full Custom", "Partial Custom", "Partial Light"]
        );
        assert_eq!(
            custom
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["full", "partial", "partial-light"]
        );

        let partial = entries
            .iter()
            .find(|entry| entry.id == "partial")
            .expect("partial theme listed");
        assert_eq!(partial.mode, ThemeMode::Dark);
        assert_eq!(partial.swatches, ["#050505", "#101010", "#5E9BFF"]);

        cx.update(|cx| {
            gpui_kit::init(cx);

            let partial_config = load_custom_theme_config(&dir.path().join("partial.json"), cx)
                .expect("partial dark theme loads");
            assert_eq!(partial_config.name.as_ref(), "Partial Custom");
            assert_eq!(partial_config.mode, ThemeMode::Dark);
            assert_eq!(partial_config.colors.background.as_deref(), Some("#101010"));
            assert_eq!(partial_config.colors.foreground.as_deref(), Some("#EAEAEA"));
            assert_eq!(partial_config.colors.title_bar.as_deref(), Some("#050505"));
            assert_eq!(partial_config.colors.border.as_deref(), Some("#2A2F3D"));
            assert_eq!(partial_config.colors.sidebar.as_deref(), Some("#1B1E26"));
            assert_eq!(
                serde_json::to_value(&partial_config.highlight).unwrap(),
                serde_json::to_value(&kestrel_dark_theme().highlight).unwrap(),
                "partial custom theme inherits the dark base syntax palette"
            );

            let light_config = load_custom_theme_config(&dir.path().join("partial-light.json"), cx)
                .expect("partial light theme loads");
            assert_eq!(light_config.mode, ThemeMode::Light);
            assert_eq!(light_config.colors.background.as_deref(), Some("#FAFAFA"));
            assert_eq!(light_config.colors.title_bar.as_deref(), Some("#E9EBF0"));
            assert_eq!(light_config.colors.border.as_deref(), Some("#E3E6EB"));
            assert_eq!(
                serde_json::to_value(&light_config.highlight).unwrap(),
                serde_json::to_value(&builtin_kestrel_light_theme(cx).highlight).unwrap(),
                "partial light theme inherits the light base syntax palette"
            );

            let full_config = load_custom_theme_config(&dir.path().join("full.json"), cx)
                .expect("full theme loads");
            assert_eq!(full_config.name.as_ref(), "Full Custom");
            assert_eq!(full_config.colors.background.as_deref(), Some("#202020"));
            assert_eq!(full_config.colors.border.as_deref(), Some("#2A2F3D"));
        });
    }

    #[test]
    fn import_theme_roundtrips_and_sanitizes_the_filename() {
        let themes = tempdir().expect("themes temp dir");
        let source_dir = tempdir().expect("source temp dir");
        let source = source_dir.path().join("source.json");
        let raw = serde_json::to_string_pretty(&serde_json::json!({
            "name": "Sunset Glow! // ../ Edition",
            "mode": "dark",
            "colors": {
                "background": "#202020"
            }
        }))
        .unwrap();
        std::fs::write(&source, &raw).unwrap();

        let entry = import_theme_into_dir(&source, themes.path()).expect("theme imports");
        assert_eq!(entry.id, "custom-sunset-glow-edition");
        assert_eq!(entry.name, "Sunset Glow! // ../ Edition");
        assert_eq!(entry.mode, ThemeMode::Dark);
        assert!(entry.is_custom);
        assert_eq!(entry.swatches, ["#0F1117", "#202020", "#5E9BFF"]);

        let destination = themes.path().join("custom-sunset-glow-edition.json");
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), raw);
        assert!(
            list_themes_in(Some(themes.path()))
                .iter()
                .any(|listed| listed.id == entry.id && listed.name == entry.name)
        );

        let invalid = source_dir.path().join("invalid.json");
        std::fs::write(&invalid, "{ not json").unwrap();
        assert!(import_theme_into_dir(&invalid, themes.path()).is_err());

        let unnamed = source_dir.path().join("unnamed.json");
        std::fs::write(&unnamed, r##"{"name":"   ","mode":"dark","colors":{}}"##).unwrap();
        assert!(import_theme_into_dir(&unnamed, themes.path()).is_err());

        assert_eq!(slugify_theme_name("!!!"), "theme");
        assert_eq!(slugify_theme_name("  Tokyo Night  "), "tokyo-night");
    }

    #[gpui_kit::test]
    fn apply_theme_updates_active_state_and_export_serializes_pretty_json(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);

            assert!(apply_theme(KESTREL_MIDNIGHT_ID, None, cx));
            assert_eq!(active_theme_id(cx), KESTREL_MIDNIGHT_ID);
            assert!(Theme::global(cx).is_dark());
            assert_eq!(Theme::global(cx).theme_name().as_ref(), "Kestrel Midnight");

            assert!(apply_theme(TOKYO_NIGHT_ID, None, cx));
            assert_eq!(active_theme_id(cx), TOKYO_NIGHT_ID);
            assert_eq!(Theme::global(cx).theme_name().as_ref(), "Tokyo Night");
            assert_eq!(active_state(cx).last_dark_id, TOKYO_NIGHT_ID);

            let json = export_active_theme_json(cx).expect("active theme exports");
            assert!(json.contains('\n'), "exported theme is pretty JSON");
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(value["name"], "Tokyo Night");
            assert_eq!(value["mode"], "dark");
        });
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
