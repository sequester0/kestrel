//! Persisted workspace session state and the pure restore planner.
//!
//! The workspace keeps one [`WorkspaceSession`] describing its open tabs, the active tab and the
//! sidebar layout. [`SessionStore`] writes that document atomically and refuses stale writes from
//! slow background saves, while [`restore_plan`] filters and remaps saved tabs against the current
//! profile list and registered providers without touching any live session.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gpui_kit::{Bounds, Pixels, Size, WindowBounds, point, px, size};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use kestrel_core::{ConnectionProfile, CoreResult, ProviderRegistry};

use crate::workspace_view::{PanelFlavor, panel_flavor_for};

/// Schema version of the persisted workspace document.
pub const SESSION_VERSION: u32 = 1;

/// Where the SQL console result pane is docked relative to the editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultSplitOrientation {
    /// Results are docked below the editor.
    #[default]
    Bottom,
    /// Results are docked to the right of the editor.
    Right,
}

/// Last window presentation state remembered across launches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedWindowMode {
    /// Normal resizable window.
    Windowed,
    /// Maximized window; the saved rectangle is its restore bounds.
    Maximized,
    /// Fullscreen window; the saved rectangle is its restore bounds.
    Fullscreen,
}

/// Persisted window mode and screen-space rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SavedWindow {
    /// Presentation mode the window was in.
    pub mode: SavedWindowMode,
    /// Left edge in screen coordinates.
    pub x: f32,
    /// Top edge in screen coordinates.
    pub y: f32,
    /// Window width in logical pixels.
    pub width: f32,
    /// Window height in logical pixels.
    pub height: f32,
}

impl SavedWindow {
    /// Captures the current window bounds in a persistable form.
    pub fn from_window_bounds(bounds: WindowBounds) -> Self {
        let (mode, bounds) = match bounds {
            WindowBounds::Windowed(bounds) => (SavedWindowMode::Windowed, bounds),
            WindowBounds::Maximized(bounds) => (SavedWindowMode::Maximized, bounds),
            WindowBounds::Fullscreen(bounds) => (SavedWindowMode::Fullscreen, bounds),
        };
        Self {
            mode,
            x: f32::from(bounds.origin.x),
            y: f32::from(bounds.origin.y),
            width: f32::from(bounds.size.width),
            height: f32::from(bounds.size.height),
        }
    }
}

fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

fn sane_positive(value: f32, fallback: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

fn window_bounds_from_rect(
    mode: SavedWindowMode,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
) -> WindowBounds {
    let rect = Bounds::new(point(px(x), px(y)), size(px(width), px(height)));
    match mode {
        SavedWindowMode::Windowed => WindowBounds::Windowed(rect),
        SavedWindowMode::Maximized => WindowBounds::Maximized(rect),
        SavedWindowMode::Fullscreen => WindowBounds::Fullscreen(rect),
    }
}

/// Adapts persisted window bounds to the currently connected displays.
///
/// Invalid dimensions fall back to `min_size`. When displays are present, the saved rectangle is
/// matched to the display it overlaps most; an off-screen rectangle (for example from an
/// unplugged monitor) falls back to the primary display at `displays[0]`. The size and position
/// are then clamped so the window stays reachable on that display.
pub fn resolve_window_bounds(
    saved: SavedWindow,
    displays: &[Bounds<Pixels>],
    min_size: Size<Pixels>,
) -> WindowBounds {
    let min_width = sane_positive(min_size.width.as_f32(), 0.0);
    let min_height = sane_positive(min_size.height.as_f32(), 0.0);

    let mut width = sane_positive(saved.width, min_width);
    let mut height = sane_positive(saved.height, min_height);
    let mut x = finite_or(saved.x, 0.0);
    let mut y = finite_or(saved.y, 0.0);

    if displays.is_empty() {
        width = width.max(min_width);
        height = height.max(min_height);
        return window_bounds_from_rect(saved.mode, x, y, width, height);
    }

    let display_rect = |display: &Bounds<Pixels>| {
        (
            finite_or(display.origin.x.as_f32(), 0.0),
            finite_or(display.origin.y.as_f32(), 0.0),
            sane_positive(display.size.width.as_f32(), 0.0),
            sane_positive(display.size.height.as_f32(), 0.0),
        )
    };

    let mut chosen = 0usize;
    let mut best_area = 0.0f32;
    for (index, display) in displays.iter().enumerate() {
        let (dx, dy, dw, dh) = display_rect(display);
        let left = x.max(dx);
        let right = (x + width).min(dx + dw);
        let top = y.max(dy);
        let bottom = (y + height).min(dy + dh);
        let area = (right - left).max(0.0) * (bottom - top).max(0.0);
        if area > best_area {
            best_area = area;
            chosen = index;
        }
    }

    let (dx, dy, dw, dh) = display_rect(&displays[chosen]);
    width = width.clamp(min_width.min(dw), dw);
    height = height.clamp(min_height.min(dh), dh);
    let max_x = (dx + dw - width).max(dx);
    let max_y = (dy + dh - height).max(dy);
    x = x.clamp(dx, max_x);
    y = y.clamp(dy, max_y);

    window_bounds_from_rect(saved.mode, x, y, width, height)
}

/// Persisted workspace session state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSession {
    /// Schema version written by the app that saved the document.
    pub version: u32,
    /// Saved tabs in display order.
    #[serde(default)]
    pub tabs: Vec<SavedTab>,
    /// Index of the active tab in `tabs`, if any.
    #[serde(default)]
    pub active_tab: Option<usize>,
    /// Persisted sidebar layout.
    #[serde(default)]
    pub sidebar: SavedSidebar,
    /// Persisted AI Copilot island layout.
    #[serde(default)]
    pub copilot: SavedCopilot,
    /// Where the SQL console result pane is docked.
    #[serde(default)]
    pub sql_result_orientation: ResultSplitOrientation,
    /// Last window mode, position and size, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<SavedWindow>,
}

impl Default for WorkspaceSession {
    fn default() -> Self {
        Self {
            version: SESSION_VERSION,
            tabs: Vec::new(),
            active_tab: None,
            sidebar: SavedSidebar::default(),
            copilot: SavedCopilot::default(),
            sql_result_orientation: ResultSplitOrientation::default(),
            window: None,
        }
    }
}

/// Persisted AI Copilot island layout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedCopilot {
    /// Whether the Copilot island is open.
    pub open: bool,
    /// Copilot island width in logical pixels.
    pub width: f32,
}

impl Default for SavedCopilot {
    fn default() -> Self {
        Self {
            open: false,
            width: 400.0,
        }
    }
}

/// Persisted sidebar layout.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedSidebar {
    /// Whether the object explorer is collapsed to its icon rail.
    #[serde(default)]
    pub collapsed: bool,
    /// Sidebar width when expanded, when the user changed it from the default.
    #[serde(default)]
    pub width: Option<f32>,
}

/// Identity of the table a SQL console tab was opened to preview.
///
/// Consoles opened by double-clicking a table in the explorer carry this source so their tab
/// title is the table name and reopening the same table focuses the existing tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenedTableSource {
    /// Connection profile the table belongs to.
    pub connection_id: Uuid,
    /// Database the table lives in, or `None` for the profile default.
    #[serde(default)]
    pub database: Option<String>,
    /// Schema the table lives in, when the provider reports one.
    #[serde(default)]
    pub schema: Option<String>,
    /// Table name.
    pub name: String,
}

/// Active query mode of a MongoDB collection tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MongoTabMode {
    /// Filter/sort/projection `find` query.
    #[default]
    Find,
    /// Aggregation pipeline editor.
    Aggregate,
}

/// One saved workspace tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedTab {
    /// One SQL console of a connection.
    Sql {
        /// Connection profile the console belongs to.
        connection_id: Uuid,
        /// Console ordinal shown in the tab title.
        ordinal: u32,
        /// Active database of the console, or `None` for the profile default.
        #[serde(default)]
        database: Option<String>,
        /// Editor text.
        #[serde(default)]
        text: String,
        /// Table this console was opened from, when it is a table preview tab.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        table_source: Option<OpenedTableSource>,
    },
    /// Redis key/value browser.
    Kv {
        /// Connection profile the panel belongs to.
        connection_id: Uuid,
        /// Selected logical database index.
        db_index: u32,
    },
    /// Kafka browser selection. Record payloads stay in memory.
    Kafka {
        connection_id: Uuid,
        topic: Option<String>,
        partition: Option<i32>,
    },
    /// RabbitMQ queue browser.
    Queue {
        /// Connection profile the panel belongs to.
        connection_id: Uuid,
        /// Selected virtual host.
        vhost: String,
        /// Whether the exchanges tab was active instead of queues.
        exchanges: bool,
    },
    /// S3/MinIO bucket browser.
    Bucket {
        /// Connection profile the panel belongs to.
        connection_id: Uuid,
        /// Selected bucket.
        bucket: String,
        /// Current prefix inside the bucket.
        prefix: String,
    },
    /// Jenkins CI/CD browser.
    CiCd {
        /// Connection profile the panel belongs to.
        connection_id: Uuid,
        /// Current folder path, empty for the root.
        folder: String,
        /// Selected job path, if any.
        job: Option<String>,
    },
    /// MongoDB collection browser.
    Document {
        /// Connection profile the panel belongs to.
        connection_id: Uuid,
        /// Collection database, when one is open.
        #[serde(default)]
        database: Option<String>,
        /// Collection name, or `None` for the connection landing tab.
        #[serde(default)]
        collection: Option<String>,
        /// Whether the collection is a view, which cannot be edited.
        #[serde(default)]
        view: bool,
        /// Active query mode.
        #[serde(default)]
        mode: MongoTabMode,
        /// Saved find filter text.
        #[serde(default)]
        filter: String,
        /// Saved find sort specification text.
        #[serde(default)]
        sort: String,
        /// Saved find projection text.
        #[serde(default)]
        projection: String,
        /// Saved aggregation pipeline text.
        #[serde(default)]
        pipeline: String,
    },
    /// Generic connection summary panel.
    Summary {
        /// Connection profile shown by the panel.
        connection_id: Uuid,
    },
}

impl SavedTab {
    /// Connection profile this tab belongs to.
    pub fn connection_id(&self) -> Uuid {
        match self {
            Self::Sql { connection_id, .. }
            | Self::Kv { connection_id, .. }
            | Self::Kafka { connection_id, .. }
            | Self::Queue { connection_id, .. }
            | Self::Bucket { connection_id, .. }
            | Self::CiCd { connection_id, .. }
            | Self::Document { connection_id, .. }
            | Self::Summary { connection_id } => *connection_id,
        }
    }

    /// Panel flavor that must serve this tab's connection.
    pub fn flavor(&self) -> PanelFlavor {
        match self {
            Self::Sql { .. } => PanelFlavor::Sql,
            Self::Kv { .. } => PanelFlavor::Kv,
            Self::Kafka { .. } => PanelFlavor::Kafka,
            Self::Queue { .. } => PanelFlavor::Queue,
            Self::Bucket { .. } => PanelFlavor::Bucket,
            Self::CiCd { .. } => PanelFlavor::CiCd,
            Self::Document { .. } => PanelFlavor::Document,
            Self::Summary { .. } => PanelFlavor::Generic,
        }
    }
}

/// Outcome of loading the persisted workspace session.
#[derive(Debug, Clone, PartialEq)]
pub enum LoadOutcome {
    /// No session document exists yet.
    Missing,
    /// A valid supported session document was loaded.
    Loaded(WorkspaceSession),
    /// The file was not valid JSON; it was moved aside as `.corrupt`.
    Corrupt,
    /// The file was written by a newer Kestrel version.
    Unsupported,
    /// The file could not be read, or an invalid file could not be moved aside safely.
    Unreadable,
}

/// Atomic, version-guarded persistence for [`WorkspaceSession`].
pub struct SessionStore {
    path: PathBuf,
    last_written: Mutex<u64>,
}

impl SessionStore {
    /// Default session path inside the platform configuration directory.
    pub fn default_path() -> Option<PathBuf> {
        directories::ProjectDirs::from("dev", "kestrel", "kestrel")
            .map(|dirs| dirs.config_dir().join("workspace_state.json"))
    }

    /// Creates a store backed by an explicit file path.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            last_written: Mutex::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, u64> {
        self.last_written
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn temp_path(&self, seq: u64) -> PathBuf {
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("workspace_state.json");
        self.path
            .with_file_name(format!("{file_name}.tmp.{}.{seq}", std::process::id()))
    }

    fn corrupt_path(&self) -> PathBuf {
        let mut name = self.path.as_os_str().to_os_string();
        name.push(".corrupt");
        PathBuf::from(name)
    }

    /// Loads the persisted session, quarantining an invalid document.
    pub fn load(&self) -> LoadOutcome {
        let raw = match std::fs::read(&self.path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return LoadOutcome::Missing;
            }
            Err(err) => {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %err,
                    "could not read the workspace session file"
                );
                return LoadOutcome::Unreadable;
            }
        };

        // Check the schema version before decoding the full document so a newer version with
        // unknown tab variants is reported as unsupported instead of being quarantined as corrupt.
        #[derive(Deserialize)]
        struct VersionHeader {
            version: u32,
        }
        if let Ok(header) = serde_json::from_slice::<VersionHeader>(&raw)
            && header.version > SESSION_VERSION
        {
            return LoadOutcome::Unsupported;
        }

        let session: WorkspaceSession = match serde_json::from_slice(&raw) {
            Ok(session) => session,
            Err(err) => {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %err,
                    "workspace session file is corrupt; moving it aside"
                );
                let backup = self.corrupt_path();
                if let Err(rename_err) = std::fs::rename(&self.path, &backup) {
                    tracing::warn!(
                        path = %self.path.display(),
                        backup = %backup.display(),
                        error = %rename_err,
                        "could not move the corrupt workspace session file aside"
                    );
                    return LoadOutcome::Unreadable;
                }
                return LoadOutcome::Corrupt;
            }
        };
        if session.version > SESSION_VERSION {
            return LoadOutcome::Unsupported;
        }
        LoadOutcome::Loaded(session)
    }

    /// Writes `session` atomically unless `seq` is not newer than the last written sequence.
    ///
    /// Holding the sequence mutex across the write guarantees that a slow background save can
    /// never overwrite a newer save, such as the final save on quit.
    pub fn save(&self, seq: u64, session: &WorkspaceSession) -> CoreResult<()> {
        let mut guard = self.lock();
        if seq <= *guard {
            return Ok(());
        }

        let bytes = serde_json::to_vec_pretty(session)?;
        let tmp_path = self.temp_path(seq);
        let write_result = (|| -> CoreResult<()> {
            if let Some(parent) = self.path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&tmp_path, &self.path)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        *guard = seq;
        Ok(())
    }
}

/// Global handle sharing one [`SessionStore`] across the application.
#[derive(Clone)]
pub struct SharedSessionStore(pub Arc<SessionStore>);

impl gpui_kit::Global for SharedSessionStore {}

/// Filters saved tabs against the current profiles/providers and remaps the active tab.
///
/// A tab survives only when its connection profile still exists and its panel flavor matches
/// [`panel_flavor_for`]. Non-SQL, non-document tabs are deduplicated per connection (first one
/// wins), document tabs are deduplicated per `(connection, database, collection)`, while a
/// connection may keep any number of SQL consoles in their saved order. If the active tab was
/// dropped, the nearest surviving tab to its left is selected, falling back to the first survivor.
pub fn restore_plan(
    session: &WorkspaceSession,
    profiles: &[ConnectionProfile],
    providers: &ProviderRegistry,
) -> (Vec<SavedTab>, Option<usize>) {
    let profiles: HashMap<Uuid, &ConnectionProfile> = profiles
        .iter()
        .map(|profile| (profile.id, profile))
        .collect();
    let mut kept = Vec::new();
    let mut remap = vec![None; session.tabs.len()];
    let mut seen_non_sql = HashSet::new();
    let mut seen_documents = HashSet::new();

    for (index, tab) in session.tabs.iter().enumerate() {
        let Some(profile) = profiles.get(&tab.connection_id()) else {
            continue;
        };
        let expected = panel_flavor_for(profile.kind, providers.supports(profile.kind));
        if tab.flavor() != expected {
            continue;
        }
        match tab {
            SavedTab::Sql { .. } => {}
            SavedTab::Document {
                connection_id,
                database,
                collection,
                ..
            } => {
                if !seen_documents.insert((*connection_id, database.clone(), collection.clone())) {
                    continue;
                }
            }
            _ => {
                if !seen_non_sql.insert(tab.connection_id()) {
                    continue;
                }
            }
        }
        remap[index] = Some(kept.len());
        kept.push(tab.clone());
    }

    let active_tab = match session.active_tab {
        None => None,
        Some(active) => match remap.get(active).copied().flatten() {
            Some(new_index) => Some(new_index),
            None => {
                let left = (0..active.min(session.tabs.len()))
                    .rev()
                    .find_map(|index| remap[index]);
                left.or_else(|| (!kept.is_empty()).then_some(0))
            }
        },
    };

    (kept, active_tab)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use gpui_kit::{Bounds, WindowBounds, point, px, size};
    use kestrel_core::{
        AuthMethod, ConnectionProfile, ConnectionProvider, CoreError, CoreResult, Environment,
        ProviderFactory, SecretKey, SecretStore, ServiceKind,
    };
    use uuid::Uuid;

    use super::{
        LoadOutcome, MongoTabMode, ResultSplitOrientation, SESSION_VERSION, SavedCopilot,
        SavedSidebar, SavedTab, SavedWindow, SavedWindowMode, SessionStore, WorkspaceSession,
        resolve_window_bounds, restore_plan,
    };

    fn sample_session() -> WorkspaceSession {
        WorkspaceSession {
            version: SESSION_VERSION,
            tabs: vec![
                SavedTab::Sql {
                    connection_id: Uuid::new_v4(),
                    ordinal: 2,
                    database: Some("score_rp".to_string()),
                    text: "SELECT 1".to_string(),
                    table_source: None,
                },
                SavedTab::Kv {
                    connection_id: Uuid::new_v4(),
                    db_index: 3,
                },
                SavedTab::Queue {
                    connection_id: Uuid::new_v4(),
                    vhost: "prod".to_string(),
                    exchanges: true,
                },
                SavedTab::Bucket {
                    connection_id: Uuid::new_v4(),
                    bucket: "photos".to_string(),
                    prefix: "2024/".to_string(),
                },
                SavedTab::CiCd {
                    connection_id: Uuid::new_v4(),
                    folder: "team".to_string(),
                    job: Some("team/release".to_string()),
                },
                SavedTab::Summary {
                    connection_id: Uuid::new_v4(),
                },
            ],
            active_tab: Some(2),
            sidebar: SavedSidebar {
                collapsed: true,
                width: Some(320.0),
            },
            copilot: SavedCopilot::default(),
            sql_result_orientation: ResultSplitOrientation::Bottom,
            window: Some(SavedWindow {
                mode: SavedWindowMode::Maximized,
                x: 120.0,
                y: 80.0,
                width: 1600.0,
                height: 1000.0,
            }),
        }
    }

    #[test]
    fn saved_2k_window_clamps_to_1080p_display() {
        let display = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));
        let saved = SavedWindow {
            mode: SavedWindowMode::Windowed,
            x: 0.0,
            y: 0.0,
            width: 2560.0,
            height: 1440.0,
        };

        assert_eq!(
            resolve_window_bounds(saved, &[display], size(px(900.), px(600.))),
            WindowBounds::Windowed(Bounds::new(
                point(px(0.), px(0.)),
                size(px(1920.), px(1080.)),
            ))
        );
    }

    #[test]
    fn maximized_2k_window_clamps_to_1080p_display() {
        let display = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));
        let saved = SavedWindow {
            mode: SavedWindowMode::Maximized,
            x: 0.0,
            y: 0.0,
            width: 2560.0,
            height: 1440.0,
        };

        assert_eq!(
            resolve_window_bounds(saved, &[display], size(px(900.), px(600.))),
            WindowBounds::Maximized(Bounds::new(
                point(px(0.), px(0.)),
                size(px(1920.), px(1080.)),
            ))
        );
    }

    #[test]
    fn offscreen_second_monitor_window_snaps_to_primary_display() {
        let primary = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));
        let saved = SavedWindow {
            mode: SavedWindowMode::Windowed,
            x: 2600.0,
            y: 0.0,
            width: 1280.0,
            height: 720.0,
        };

        assert_eq!(
            resolve_window_bounds(saved, &[primary], size(px(900.), px(600.))),
            WindowBounds::Windowed(Bounds::new(
                point(px(640.), px(0.)),
                size(px(1280.), px(720.)),
            ))
        );
    }

    #[test]
    fn connected_second_monitor_preserves_position() {
        let primary = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));
        let secondary = Bounds::new(point(px(1920.), px(0.)), size(px(2560.), px(1440.)));
        let saved = SavedWindow {
            mode: SavedWindowMode::Windowed,
            x: 2020.0,
            y: 100.0,
            width: 1280.0,
            height: 720.0,
        };

        assert_eq!(
            resolve_window_bounds(saved, &[primary, secondary], size(px(900.), px(600.))),
            WindowBounds::Windowed(Bounds::new(
                point(px(2020.), px(100.)),
                size(px(1280.), px(720.)),
            ))
        );
    }

    #[test]
    fn invalid_window_dimensions_fall_back_to_minimum_size() {
        let display = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));
        let saved = SavedWindow {
            mode: SavedWindowMode::Windowed,
            x: f32::NAN,
            y: 40.0,
            width: f32::NAN,
            height: -20.0,
        };

        assert_eq!(
            resolve_window_bounds(saved, &[display], size(px(900.), px(600.))),
            WindowBounds::Windowed(Bounds::new(
                point(px(0.), px(40.)),
                size(px(900.), px(600.)),
            ))
        );
    }

    #[test]
    fn window_state_round_trips_and_old_sessions_default_to_none() {
        let saved = SavedWindow {
            mode: SavedWindowMode::Maximized,
            x: -120.0,
            y: 40.0,
            width: 1800.0,
            height: 1000.0,
        };
        let session = WorkspaceSession {
            version: SESSION_VERSION,
            window: Some(saved),
            ..WorkspaceSession::default()
        };
        let json = serde_json::to_string(&session).expect("encode session");
        assert!(json.contains("\"maximized\""));
        let decoded: WorkspaceSession = serde_json::from_str(&json).expect("decode session");
        assert_eq!(decoded.window, Some(saved));

        let legacy: WorkspaceSession = serde_json::from_str(&format!(
            "{{\"version\":{SESSION_VERSION},\"tabs\":[],\"active_tab\":null}}"
        ))
        .expect("decode legacy session");
        assert_eq!(legacy.window, None);

        let serialized =
            serde_json::to_string(&WorkspaceSession::default()).expect("encode default");
        assert!(!serialized.contains("\"window\""));
    }

    #[test]
    fn copilot_layout_round_trips_and_legacy_sessions_default_to_closed() {
        let session = WorkspaceSession {
            copilot: SavedCopilot {
                open: true,
                width: 520.0,
            },
            ..WorkspaceSession::default()
        };
        let json = serde_json::to_string(&session).expect("encode session");
        let decoded: WorkspaceSession = serde_json::from_str(&json).expect("decode session");
        assert_eq!(decoded.copilot, session.copilot);

        let legacy: WorkspaceSession = serde_json::from_str(&format!(
            "{{\"version\":{SESSION_VERSION},\"tabs\":[],\"active_tab\":null}}"
        ))
        .expect("decode legacy session");
        assert_eq!(
            legacy.copilot,
            SavedCopilot {
                open: false,
                width: 400.0
            }
        );
        assert_eq!(
            legacy.sql_result_orientation,
            ResultSplitOrientation::Bottom
        );
    }

    #[test]
    fn result_split_orientation_round_trips_in_workspace_session() {
        let session = WorkspaceSession {
            sql_result_orientation: ResultSplitOrientation::Right,
            ..WorkspaceSession::default()
        };
        let json = serde_json::to_string(&session).expect("encode session");
        assert!(
            json.contains("\"sql_result_orientation\":\"right\""),
            "{json}"
        );
        let decoded: WorkspaceSession = serde_json::from_str(&json).expect("decode session");
        assert_eq!(
            decoded.sql_result_orientation,
            ResultSplitOrientation::Right
        );

        let legacy: WorkspaceSession = serde_json::from_str(&format!(
            "{{\"version\":{SESSION_VERSION},\"tabs\":[],\"active_tab\":null}}"
        ))
        .expect("decode legacy session");
        assert_eq!(
            legacy.sql_result_orientation,
            ResultSplitOrientation::Bottom
        );
    }

    #[test]
    fn session_store_round_trips_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let store = SessionStore::new(path.clone());
        assert_eq!(store.load(), LoadOutcome::Missing);

        let session = sample_session();
        store.save(1, &session).expect("save session");
        assert_eq!(store.load(), LoadOutcome::Loaded(session));

        let names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .to_string()
            })
            .collect();
        assert_eq!(names, vec!["workspace_state.json".to_string()]);
        assert!(
            !names.iter().any(|name| name.contains(".tmp.")),
            "no temp file may survive a save"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn corrupt_session_is_moved_aside() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        std::fs::write(&path, b"{ not json").expect("write corrupt file");
        let store = SessionStore::new(path.clone());

        assert_eq!(store.load(), LoadOutcome::Corrupt);
        assert!(!path.exists());
        let backup = dir.path().join("workspace_state.json.corrupt");
        assert_eq!(
            std::fs::read_to_string(&backup).expect("backup exists"),
            "{ not json"
        );
    }

    #[test]
    fn newer_session_version_is_unsupported_and_left_untouched() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let session = WorkspaceSession {
            version: SESSION_VERSION + 1,
            ..sample_session()
        };
        std::fs::write(&path, serde_json::to_vec(&session).expect("encode")).expect("write");
        let store = SessionStore::new(path.clone());

        assert_eq!(store.load(), LoadOutcome::Unsupported);
        assert!(path.exists());
    }

    #[test]
    fn newer_session_with_unknown_tab_kind_is_unsupported_and_not_quarantined() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let raw = serde_json::json!({
            "version": SESSION_VERSION + 1,
            "tabs": [{
                "kind": "future_panel",
                "connection_id": Uuid::nil(),
            }],
            "active_tab": 0,
        })
        .to_string();
        std::fs::write(&path, &raw).expect("write newer session");
        let store = SessionStore::new(path.clone());

        assert_eq!(
            store.load(),
            LoadOutcome::Unsupported,
            "a newer schema with unknown tab variants must not be treated as corrupt"
        );
        assert!(
            path.exists(),
            "the newer session file must be left untouched"
        );
        assert!(
            !dir.path().join("workspace_state.json.corrupt").exists(),
            "no corrupt backup may be created for a newer session"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read newer session"),
            raw
        );
    }

    #[test]
    fn stale_sequence_numbers_are_ignored() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let store = SessionStore::new(path.clone());
        let newer = sample_session();
        let stale = WorkspaceSession {
            version: SESSION_VERSION,
            tabs: vec![SavedTab::Summary {
                connection_id: Uuid::new_v4(),
            }],
            active_tab: Some(0),
            sidebar: SavedSidebar::default(),
            copilot: SavedCopilot::default(),
            sql_result_orientation: ResultSplitOrientation::Bottom,
            window: None,
        };

        store.save(2, &newer).expect("newer save");
        store.save(1, &stale).expect("stale save is ignored");
        store.save(2, &stale).expect("equal save is ignored");
        assert_eq!(store.load(), LoadOutcome::Loaded(newer.clone()));

        store.save(3, &stale).expect("later save");
        assert_eq!(store.load(), LoadOutcome::Loaded(stale));
    }

    struct StubFactory(ServiceKind);

    #[async_trait]
    impl ProviderFactory for StubFactory {
        fn kind(&self) -> ServiceKind {
            self.0
        }

        async fn connect(
            &self,
            _profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Err(CoreError::Unsupported("test stub"))
        }
    }

    fn registry(kinds: &[ServiceKind]) -> kestrel_core::ProviderRegistry {
        let registry = kestrel_core::ProviderRegistry::new();
        for kind in kinds {
            registry.register(Arc::new(StubFactory(*kind)));
        }
        registry
    }

    fn profile(kind: ServiceKind) -> ConnectionProfile {
        ConnectionProfile::new(
            "test",
            kind,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "user".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        )
    }

    #[test]
    fn kafka_tab_round_trips_only_the_selected_topic_and_partition() {
        let profile = profile(ServiceKind::Kafka);
        let tab = SavedTab::Kafka {
            connection_id: profile.id,
            topic: Some("events".into()),
            partition: Some(7),
        };
        let json = serde_json::to_value(&tab).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 4);
        assert_eq!(serde_json::from_value::<SavedTab>(json).unwrap(), tab);
        assert_eq!(tab.flavor(), super::PanelFlavor::Kafka);
    }

    #[test]
    fn restore_plan_drops_deleted_profiles_and_remaps_the_active_tab() {
        let kept = profile(ServiceKind::Postgres);
        let deleted = profile(ServiceKind::Postgres);
        let providers = registry(&[ServiceKind::Postgres]);
        let session = WorkspaceSession {
            version: SESSION_VERSION,
            tabs: vec![
                SavedTab::Sql {
                    connection_id: kept.id,
                    ordinal: 1,
                    database: None,
                    text: String::new(),
                    table_source: None,
                },
                SavedTab::Sql {
                    connection_id: deleted.id,
                    ordinal: 1,
                    database: None,
                    text: String::new(),
                    table_source: None,
                },
                SavedTab::Sql {
                    connection_id: kept.id,
                    ordinal: 2,
                    database: None,
                    text: String::new(),
                    table_source: None,
                },
            ],
            active_tab: Some(1),
            sidebar: SavedSidebar::default(),
            copilot: SavedCopilot::default(),
            sql_result_orientation: ResultSplitOrientation::Bottom,
            window: None,
        };

        let (tabs, active) = restore_plan(&session, std::slice::from_ref(&kept), &providers);
        assert_eq!(tabs.len(), 2);
        assert!(matches!(&tabs[0], SavedTab::Sql { ordinal: 1, .. }));
        assert!(matches!(&tabs[1], SavedTab::Sql { ordinal: 2, .. }));
        assert_eq!(
            active,
            Some(0),
            "a dropped active tab maps to the nearest left survivor"
        );

        // Dropping the active first tab with no survivor to its left picks the first survivor.
        let first_deleted = WorkspaceSession {
            version: SESSION_VERSION,
            tabs: vec![
                SavedTab::Sql {
                    connection_id: deleted.id,
                    ordinal: 1,
                    database: None,
                    text: String::new(),
                    table_source: None,
                },
                SavedTab::Sql {
                    connection_id: kept.id,
                    ordinal: 3,
                    database: None,
                    text: String::new(),
                    table_source: None,
                },
            ],
            active_tab: Some(0),
            sidebar: SavedSidebar::default(),
            copilot: SavedCopilot::default(),
            sql_result_orientation: ResultSplitOrientation::Bottom,
            window: None,
        };
        let (tabs, active) = restore_plan(&first_deleted, std::slice::from_ref(&kept), &providers);
        assert_eq!(tabs.len(), 1);
        assert_eq!(
            active,
            Some(0),
            "with no left survivor the first survivor becomes active"
        );

        let empty = restore_plan(
            &WorkspaceSession {
                version: SESSION_VERSION,
                tabs: vec![SavedTab::Summary {
                    connection_id: deleted.id,
                }],
                active_tab: Some(0),
                sidebar: SavedSidebar::default(),
                copilot: SavedCopilot::default(),
                sql_result_orientation: ResultSplitOrientation::Bottom,
                window: None,
            },
            &[kept],
            &providers,
        );
        assert_eq!(empty, (Vec::new(), None));
    }

    #[test]
    fn restore_plan_drops_tabs_when_the_service_kind_changed() {
        let original = profile(ServiceKind::Postgres);
        let id = original.id;
        let mut changed = original;
        let providers = registry(&[ServiceKind::Postgres, ServiceKind::Redis]);
        let session = WorkspaceSession {
            version: SESSION_VERSION,
            tabs: vec![
                SavedTab::Sql {
                    connection_id: id,
                    ordinal: 1,
                    database: None,
                    text: String::new(),
                    table_source: None,
                },
                SavedTab::Kv {
                    connection_id: id,
                    db_index: 4,
                },
            ],
            active_tab: Some(0),
            sidebar: SavedSidebar::default(),
            copilot: SavedCopilot::default(),
            sql_result_orientation: ResultSplitOrientation::Bottom,
            window: None,
        };

        changed.kind = ServiceKind::Redis;
        let (tabs, active) = restore_plan(&session, &[changed], &providers);
        assert_eq!(
            tabs,
            vec![SavedTab::Kv {
                connection_id: id,
                db_index: 4
            }],
            "only the tab matching the new panel flavor survives"
        );
        assert_eq!(
            active,
            Some(0),
            "the dropped active SQL tab falls back to the surviving KV tab"
        );
    }

    #[test]
    fn restore_plan_deduplicates_non_sql_tabs_and_keeps_multiple_sql_consoles() {
        let redis = profile(ServiceKind::Redis);
        let postgres = profile(ServiceKind::Postgres);
        let minio = profile(ServiceKind::Minio);
        let providers = registry(&[
            ServiceKind::Redis,
            ServiceKind::Postgres,
            ServiceKind::Minio,
        ]);
        let session = WorkspaceSession {
            version: SESSION_VERSION,
            tabs: vec![
                SavedTab::Kv {
                    connection_id: redis.id,
                    db_index: 0,
                },
                SavedTab::Kv {
                    connection_id: redis.id,
                    db_index: 1,
                },
                SavedTab::Sql {
                    connection_id: postgres.id,
                    ordinal: 1,
                    database: None,
                    text: "SELECT 1".to_string(),
                    table_source: None,
                },
                SavedTab::Sql {
                    connection_id: postgres.id,
                    ordinal: 2,
                    database: Some("analytics".to_string()),
                    text: "SELECT 2".to_string(),
                    table_source: None,
                },
                SavedTab::Bucket {
                    connection_id: minio.id,
                    bucket: "photos".to_string(),
                    prefix: String::new(),
                },
                SavedTab::Bucket {
                    connection_id: minio.id,
                    bucket: "archive".to_string(),
                    prefix: "2024/".to_string(),
                },
            ],
            active_tab: Some(5),
            sidebar: SavedSidebar::default(),
            copilot: SavedCopilot::default(),
            sql_result_orientation: ResultSplitOrientation::Bottom,
            window: None,
        };

        let (tabs, active) = restore_plan(&session, &[redis.clone(), postgres, minio], &providers);
        assert_eq!(
            tabs,
            vec![
                SavedTab::Kv {
                    connection_id: redis.id,
                    db_index: 0
                },
                SavedTab::Sql {
                    connection_id: session.tabs[2].connection_id(),
                    ordinal: 1,
                    database: None,
                    text: "SELECT 1".to_string(),
                    table_source: None,
                },
                SavedTab::Sql {
                    connection_id: session.tabs[2].connection_id(),
                    ordinal: 2,
                    database: Some("analytics".to_string()),
                    text: "SELECT 2".to_string(),
                    table_source: None,
                },
                SavedTab::Bucket {
                    connection_id: session.tabs[4].connection_id(),
                    bucket: "photos".to_string(),
                    prefix: String::new(),
                },
            ]
        );
        assert_eq!(
            active,
            Some(3),
            "a dropped duplicate active tab remaps to the preceding survivor"
        );
    }

    #[test]
    fn restore_plan_keeps_document_tabs_per_collection_and_dedupes_same_collection() {
        let mongo = profile(ServiceKind::MongoDb);
        let providers = registry(&[ServiceKind::MongoDb]);
        let orders = SavedTab::Document {
            connection_id: mongo.id,
            database: Some("shop".to_string()),
            collection: Some("orders".to_string()),
            view: false,
            mode: MongoTabMode::Find,
            filter: r#"{"status":"paid"}"#.to_string(),
            sort: r#"{"_id":-1}"#.to_string(),
            projection: r#"{"_id":1}"#.to_string(),
            pipeline: "[{\"$match\":{}}]".to_string(),
        };
        let customers = SavedTab::Document {
            connection_id: mongo.id,
            database: Some("shop".to_string()),
            collection: Some("customers".to_string()),
            view: false,
            mode: MongoTabMode::Aggregate,
            filter: String::new(),
            sort: String::new(),
            projection: String::new(),
            pipeline: "[{\"$limit\":5}]".to_string(),
        };
        let analytics_orders = SavedTab::Document {
            connection_id: mongo.id,
            database: Some("analytics".to_string()),
            collection: Some("orders".to_string()),
            view: false,
            mode: MongoTabMode::Find,
            filter: String::new(),
            sort: String::new(),
            projection: String::new(),
            pipeline: String::new(),
        };
        let session = WorkspaceSession {
            version: SESSION_VERSION,
            tabs: vec![
                orders.clone(),
                orders.clone(),
                customers.clone(),
                analytics_orders.clone(),
            ],
            active_tab: Some(2),
            sidebar: SavedSidebar::default(),
            copilot: SavedCopilot::default(),
            sql_result_orientation: ResultSplitOrientation::Bottom,
            window: None,
        };

        let (tabs, active) = restore_plan(&session, std::slice::from_ref(&mongo), &providers);
        assert_eq!(tabs, vec![orders, customers, analytics_orders]);
        assert_eq!(active, Some(1));

        let encoded = serde_json::to_string(&tabs[0]).expect("encode document tab");
        let decoded: SavedTab = serde_json::from_str(&encoded).expect("decode document tab");
        assert_eq!(decoded, tabs[0]);

        let legacy: SavedTab = serde_json::from_str(&format!(
            r#"{{"kind":"document","connection_id":"{}"}}"#,
            mongo.id
        ))
        .expect("decode document tab with defaults");
        assert_eq!(
            legacy,
            SavedTab::Document {
                connection_id: mongo.id,
                database: None,
                collection: None,
                view: false,
                mode: MongoTabMode::Find,
                filter: String::new(),
                sort: String::new(),
                projection: String::new(),
                pipeline: String::new(),
            }
        );
    }
}
