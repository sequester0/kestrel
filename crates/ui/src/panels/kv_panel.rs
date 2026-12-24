//! Redis-style key/value browser and editor.
//!
//! The panel borrows the [`KeyValueProvider`] capability from [`ConnectionManager`]; it never
//! opens a Redis connection itself. Keys are scanned page by page into a virtualized list, and the
//! selected key is read through a database-scoped provider so switching `db0`/`db1` never reads a
//! key from the wrong logical database.
//!
//! Every asynchronous operation is guarded by a generation counter and, where it can be replaced,
//! kept in a [`Task`] field: refreshing, switching database or closing the tab drops the previous
//! result instead of letting it overwrite the new one.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel as DockPanel, PanelEvent};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, IndexPath, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    AgentFocus, CellValue, ConnectionProfile, KvDatabase, KvTtl, KvValue, ServiceKind,
};
use uuid::Uuid;

use crate::connection_color;
use crate::connections::{ConnectionEvent, ConnectionManager, ConnectionStatus};
use crate::icons::{Lucide, service_brand_icon};
use crate::panels::format_util::{human_bytes, normalize_scan_pattern, pretty_json_or_raw};
use crate::runtime;
use crate::session::SavedTab;
use crate::state::{ProfilesModel, StatusMessage};
use crate::syntax::{detect_language, format_preview_body, highlight_text};

/// Height of the compact single-row toolbar.
const TOOLBAR_HEIGHT: Pixels = px(40.);

/// Height of one virtualized key row.
const ROW_HEIGHT: Pixels = px(26.);

/// Keys requested per scan page.
const SCAN_PAGE: usize = 200;

/// Maximum number of value bytes read for the editor.
const MAX_VALUE_BYTES: usize = 1_048_576;

/// Events raised by [`KvPanel`] so the workspace can drop its tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KvPanelEvent {
    /// The panel left the dock; the tab for this connection can be forgotten.
    Closed(Uuid),
    /// The persisted state of the panel changed and should be saved.
    SessionChanged,
}

/// A dockable key/value browser bound to one connection profile.
pub struct KvPanel {
    profile: ConnectionProfile,
    read_only: bool,
    missing: bool,
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    focus_handle: FocusHandle,

    databases: Vec<KvDatabase>,
    db_index: u32,
    database_select: Entity<SelectState<Vec<SharedString>>>,

    pattern_input: Entity<InputState>,
    keys: Vec<String>,
    cursor: Option<String>,
    scanning: bool,
    databases_loading: bool,

    selected: Option<String>,
    value: Option<KvValue>,
    value_loading: bool,
    ttl_input: Entity<InputState>,
    value_editor: Entity<TextareaState>,

    status: Option<StatusMessage>,
    scroll: UniformListScrollHandle,
    generation: u64,
    databases_task: Option<Task<()>>,
    scan_task: Option<Task<()>>,
    value_task: Option<Task<()>>,
    delete_task: Option<Task<()>>,
    needs_connect: bool,
    _subscriptions: Vec<Subscription>,
}

impl KvPanel {
    /// Builds the panel state and leases the connection without touching the network.
    fn build(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let db_index = profile
            .database
            .as_deref()
            .and_then(|database| database.trim().parse::<u32>().ok())
            .unwrap_or(0);
        let database_select = cx.new(|cx| {
            SelectState::new(
                Vec::<SharedString>::new(),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let pattern_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Filter keys…")
                .clean_on_escape()
        });
        let ttl_input = cx.new(|cx| InputState::new(window, cx).placeholder("TTL seconds"));
        let value_editor = cx.new(|cx| TextareaState::new(window, cx).auto_grow(8, 40));

        let mut this = Self {
            read_only: profile.read_only,
            profile,
            missing: false,
            profiles,
            connections: connections.clone(),
            focus_handle: cx.focus_handle(),
            databases: Vec::new(),
            db_index,
            database_select,
            pattern_input,
            keys: Vec::new(),
            cursor: None,
            scanning: false,
            databases_loading: false,
            selected: None,
            value: None,
            value_loading: false,
            ttl_input,
            value_editor,
            status: None,
            scroll: UniformListScrollHandle::new(),
            generation: 0,
            databases_task: None,
            scan_task: None,
            value_task: None,
            delete_task: None,
            needs_connect: false,
            _subscriptions: Vec::new(),
        };
        this.subscribe(window, cx);
        let id = this.profile.id;
        connections.update(cx, |manager, _| manager.add_lease(id));
        this
    }

    /// Opens the shared session and loads the database list.
    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.profile.id;
        self.connections
            .update(cx, |manager, cx| manager.ensure_connected(id, cx));
        self.load_databases(window, cx);
    }

    /// Builds the panel and leases the connection from `connections`.
    pub fn new(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(profile, profiles, connections, window, cx);
        this.connect(window, cx);
        this
    }

    /// Builds a lazily restorable panel; the first activation connects it.
    pub fn restored(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        db_index: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(profile, profiles, connections, window, cx);
        this.db_index = db_index;
        this.sync_database_select(window, cx);
        this.needs_connect = true;
        this
    }

    /// Aligns the database select with the stored `db_index` once the list is available.
    fn sync_database_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(position) = self
            .databases
            .iter()
            .position(|database| database.index == self.db_index)
        else {
            return;
        };
        self.database_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(position)), window, cx);
        });
    }

    /// Persisted session description of this panel.
    pub fn saved_tab(&self, _cx: &App) -> SavedTab {
        SavedTab::Kv {
            connection_id: self.profile.id,
            db_index: self.db_index,
        }
    }

    /// The profile this panel is bound to.
    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    /// Focus context for the AI Copilot.
    pub fn agent_focus(&self) -> AgentFocus {
        AgentFocus::Key {
            connection: self.profile.id,
            database: Some(self.db_index.to_string()),
            key: self.selected.clone(),
        }
    }

    /// Replaces the snapshot shown by the panel after an edit.
    pub fn set_profile(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        self.read_only = profile.read_only;
        self.profile = profile;
        self.missing = false;
        cx.notify();
    }

    /// Marks the panel as pointing at a profile that no longer exists.
    pub fn mark_missing(&mut self, cx: &mut Context<Self>) {
        self.missing = true;
        self.stop_tasks();
        self.keys.clear();
        self.selected = None;
        self.value = None;
        self.status = None;
        cx.notify();
    }

    /// Switches the browser to one logical database and scans it again.
    pub fn focus_database(&mut self, db_index: u32, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.db_index != db_index;
        self.db_index = db_index;
        self.sync_database_select(window, cx);
        self.keys.clear();
        self.selected = None;
        self.value = None;
        self.scan(true, window, cx);
        if changed {
            cx.emit(KvPanelEvent::SessionChanged);
        }
    }

    fn subscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pattern = self.pattern_input.clone();
        self._subscriptions.push(cx.subscribe_in(
            &pattern,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.scan(true, window, cx);
                }
            },
        ));

        let select = self.database_select.clone();
        self._subscriptions.push(cx.subscribe_in(
            &select,
            window,
            |this, _, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                let SelectEvent::Confirm(Some(label)) = event else {
                    return;
                };
                let Some(index) = label.trim_start_matches("db").trim().parse::<u32>().ok() else {
                    return;
                };
                this.focus_database(index, window, cx);
            },
        ));

        let connections = self.connections.clone();
        self._subscriptions.push(cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ConnectionEvent, window, cx| {
                let ConnectionEvent::StateChanged(id) = event else {
                    return;
                };
                if *id != this.profile.id {
                    return;
                }
                match this.connections.read(cx).status(*id) {
                    ConnectionStatus::Ready => this.load_databases(window, cx),
                    ConnectionStatus::Failed(message) => {
                        this.load_databases_failed(message.clone(), cx)
                    }
                    ConnectionStatus::Idle | ConnectionStatus::Connecting => {}
                }
                cx.notify();
            },
        ));
    }

    /// Reads the database list and starts the first scan once it arrived.
    fn load_databases(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider) = self.connections.read(cx).kv(self.profile.id) else {
            self.databases_loading = true;
            self.connections.update(cx, |manager, cx| {
                manager.ensure_connected(self.profile.id, cx)
            });
            cx.notify();
            return;
        };

        self.databases_loading = true;
        let task = runtime::spawn_io(cx, async move { provider.list_databases().await });
        self.databases_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.databases_loading = false;
                match result {
                    Ok(databases) => this.apply_databases(databases, window, cx),
                    Err(err) => {
                        this.set_error(format!("Could not list Redis databases: {err}"), cx)
                    }
                }
            });
        }));
    }

    fn load_databases_failed(&mut self, message: String, cx: &mut Context<Self>) {
        self.databases_loading = false;
        self.scanning = false;
        self.set_error(message, cx);
    }

    fn apply_databases(
        &mut self,
        databases: Vec<KvDatabase>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.databases = databases;
        let items: Vec<SharedString> = self
            .databases
            .iter()
            .map(|database| SharedString::from(format!("db{}", database.index)))
            .collect();
        let position = self
            .databases
            .iter()
            .position(|database| database.index == self.db_index)
            .unwrap_or(0);
        let previous_index = self.db_index;
        if let Some(database) = self.databases.get(position) {
            self.db_index = database.index;
        }
        let changed = self.db_index != previous_index;
        self.database_select.update(cx, |select, cx| {
            select.set_items(items, window, cx);
            select.set_selected_index(Some(IndexPath::new(position)), window, cx);
        });
        self.scan(true, window, cx);
        if changed {
            cx.emit(KvPanelEvent::SessionChanged);
        }
    }

    /// Scans the current database, either from the beginning or from the stored cursor.
    fn scan(&mut self, reset: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.missing {
            return;
        }
        let Some(provider) = self.connections.read(cx).kv(self.profile.id) else {
            self.connections.update(cx, |manager, cx| {
                manager.ensure_connected(self.profile.id, cx)
            });
            self.set_error("Not connected".to_string(), cx);
            return;
        };
        if !reset && (self.scanning || self.cursor.is_none()) {
            return;
        }

        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let pattern = normalize_scan_pattern(self.pattern_input.read(cx).value().as_ref());
        let cursor = if reset { None } else { self.cursor.clone() };
        let index = self.db_index;
        let page_cursor = cursor.clone();
        if reset {
            self.keys.clear();
            self.cursor = None;
            self.selected = None;
            self.value = None;
            self.value_loading = false;
            self.value_task = None;
        }
        self.scanning = true;
        self.status = None;
        cx.notify();

        let task = runtime::spawn_io(cx, async move {
            let database = provider.for_database(index).await?;
            database.scan(&pattern, page_cursor, SCAN_PAGE).await
        });
        self.scan_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.generation != generation {
                    return;
                }
                this.scanning = false;
                match result {
                    Ok(page) => {
                        let mut keys = page.keys;
                        keys.sort();
                        if reset {
                            this.keys = keys;
                        } else {
                            this.keys.extend(keys);
                        }
                        this.cursor = page.cursor;
                    }
                    Err(err) => this.set_error(format!("Scan failed: {err}"), cx),
                }
                cx.notify();
            });
        }));
    }

    fn select_key(&mut self, key: String, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(key);
        self.value = None;
        self.status = None;
        // The previous key's body must not stay on screen while the new one loads.
        self.ttl_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
        });
        self.value_editor.update(cx, |editor, cx| {
            editor.set_value(String::new(), window, cx);
        });
        self.load_value(window, cx);
        cx.emit(KvPanelEvent::SessionChanged);
    }

    /// Reads the selected key into the value editor.
    fn load_value(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.selected.clone() else {
            return;
        };
        let Some(provider) = self.connections.read(cx).kv(self.profile.id) else {
            return;
        };

        self.value_loading = true;
        let generation = self.generation;
        let index = self.db_index;
        cx.notify();

        let task = runtime::spawn_io(cx, async move {
            let database = provider.for_database(index).await?;
            database.get(&key, Some(MAX_VALUE_BYTES)).await
        });
        self.value_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                this.value_loading = false;
                match result {
                    Ok(Some(value)) => this.apply_value(value, window, cx),
                    Ok(None) => {
                        this.selected = None;
                        this.value = None;
                        this.set_error("The key no longer exists".to_string(), cx);
                    }
                    Err(err) => this.set_error(format!("Could not read the key: {err}"), cx),
                }
                cx.notify();
            });
        }));
    }

    fn apply_value(&mut self, value: KvValue, window: &mut Window, cx: &mut Context<Self>) {
        let ttl = match value.ttl_secs {
            Some(ttl) if ttl >= 0 => ttl.to_string(),
            _ => String::new(),
        };
        self.ttl_input.update(cx, |input, cx| {
            input.set_value(ttl, window, cx);
        });

        let raw = value_text(&value);
        let (text, _) = pretty_json_or_raw(&raw);
        self.value_editor.update(cx, |editor, cx| {
            editor.set_value(text, window, cx);
        });
        self.value = Some(value);
        self.status = None;
        cx.notify();
    }

    /// Writes the editor content back through the provider.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(key) = self.selected.clone() else {
            return;
        };
        let Some(value) = self.value.as_ref() else {
            return;
        };
        if !is_string_value(value) || value.truncated {
            return;
        }
        let Some(provider) = self.connections.read(cx).kv(self.profile.id) else {
            return;
        };
        let ttl = match parse_ttl(self.ttl_input.read(cx).value().as_ref()) {
            Ok(ttl) => ttl,
            Err(message) => {
                self.set_error(message, cx);
                return;
            }
        };
        let content = self.value_editor.read(cx).value().to_string();
        let index = self.db_index;
        let generation = self.generation;

        let task = runtime::spawn_io(cx, async move {
            let database = provider.for_database(index).await?;
            database.set(&key, content, ttl).await
        });
        self.value_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                match result {
                    Ok(()) => {
                        this.report(StatusMessage::success("Key saved"), cx);
                        this.load_value(window, cx);
                    }
                    Err(err) => this.set_error(format!("Could not save the key: {err}"), cx),
                }
                cx.notify();
            });
        }));
    }

    /// Asks for confirmation before deleting the selected key.
    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(key) = self.selected.clone() else {
            return;
        };
        let entity = cx.entity();
        let index = self.db_index;
        window.open_alert_dialog(cx, move |alert, _window, _cx| {
            let entity = entity.clone();
            let key = key.clone();
            alert
                .confirm()
                .title("Delete key")
                .description(format!(
                    "Permanently delete the Redis key `{key}`? This cannot be undone."
                ))
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let key = key.clone();
                    entity.update(cx, |this, cx| this.delete_key(index, key, window, cx));
                    true
                })
        });
    }

    /// Deletes one key, keeping its own task so it cannot be overwritten by value loads.
    fn delete_key(&mut self, index: u32, key: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(provider) = self.connections.read(cx).kv(self.profile.id) else {
            return;
        };
        let generation = self.generation;
        let provider_key = key.clone();

        let task = runtime::spawn_io(cx, async move {
            let database = provider.for_database(index).await?;
            database.delete(&[provider_key]).await
        });
        self.delete_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.generation != generation {
                    return;
                }
                match result {
                    Ok(removed) => {
                        this.keys.retain(|candidate| candidate != &key);
                        if this.selected.as_deref() == Some(key.as_str()) {
                            this.selected = None;
                            this.value = None;
                        }
                        this.report(StatusMessage::success(format!("Deleted {removed} key")), cx);
                    }
                    Err(err) => this.set_error(format!("Could not delete the key: {err}"), cx),
                }
                cx.notify();
            });
        }));
    }

    fn report(&mut self, message: StatusMessage, cx: &mut Context<Self>) {
        self.profiles.update(cx, |model, cx| {
            model.set_status(message.clone(), cx);
        });
        self.status = Some(message);
        cx.notify();
    }

    fn set_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.report(StatusMessage::error(message), cx);
    }

    fn stop_tasks(&mut self) {
        self.databases_task = None;
        self.scan_task = None;
        self.value_task = None;
        self.delete_task = None;
        self.scanning = false;
        self.value_loading = false;
        self.databases_loading = false;
        self.generation = self.generation.wrapping_add(1);
    }

    fn session_status(&self, cx: &App) -> ConnectionStatus {
        self.connections.read(cx).status(self.profile.id)
    }

    fn can_save(&self) -> bool {
        !self.read_only
            && self
                .value
                .as_ref()
                .is_some_and(|value| is_string_value(value) && !value.truncated)
            && !self.value_loading
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let status = self.session_status(cx);
        let connected = status == ConnectionStatus::Ready;
        let key_count = self.keys.len();
        let toolbar_bg = self
            .profile
            .color
            .map(|color| connection_color::toolbar_tint(color, theme.is_dark()))
            .unwrap_or_else(|| theme.secondary.opacity(0.5));

        h_flex()
            .id("kv-toolbar")
            .debug_selector(|| "kv-toolbar".to_string())
            .h(TOOLBAR_HEIGHT)
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .overflow_hidden()
            .px_2()
            .gap_2()
            .items_center()
            .bg(toolbar_bg)
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("DB"),
            )
            .child(
                h_flex()
                    .id("kv-db-select")
                    .debug_selector(|| "kv-db-select".to_string())
                    .flex_shrink_0()
                    .w(px(92.))
                    .h(px(24.))
                    .items_center()
                    .child(
                        Select::new(&self.database_select)
                            .small()
                            .w(px(92.))
                            .menu_width(px(120.))
                            .accessibility_label("Redis database"),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .max_w(px(280.))
                    .child(Input::new(&self.pattern_input).small().w_full()),
            )
            .child(
                Button::new("kv-scan")
                    .primary()
                    .small()
                    .icon(IconName::Search)
                    .label("Scan")
                    .loading(self.scanning)
                    .tooltip("Scan keys matching the filter")
                    .disabled(!connected)
                    .on_click(cx.listener(|this, _, window, cx| this.scan(true, window, cx))),
            )
            .child(
                Button::new("kv-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .accessibility_label("Refresh keys")
                    .tooltip("Reload the database list and scan again")
                    .disabled(!connected)
                    .on_click(cx.listener(|this, _, window, cx| this.load_databases(window, cx))),
            )
            .child(div().flex_1().min_w_0())
            .when(self.read_only, |this| {
                this.child(Tag::danger().small().child("READ-ONLY"))
            })
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{key_count} keys")),
            )
            .into_any_element()
    }

    fn render_keys(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        if self.keys.is_empty() {
            let message = if self.scanning || self.databases_loading {
                "Scanning keys…".to_string()
            } else {
                "No keys match the filter.".to_string()
            };
            return v_flex()
                .id("kv-empty")
                .debug_selector(|| "kv-empty".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .when(self.scanning || self.databases_loading, |this| {
                    this.child(Spinner::new().small())
                })
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(message),
                )
                .into_any_element();
        }

        let keys = Rc::new(self.keys.clone());
        let selected = self.selected.clone();
        let entity = cx.entity().downgrade();
        let item_count = keys.len();
        uniform_list("kv-keys", item_count, move |range, _window, cx| {
            range
                .map(|index| {
                    let key = keys[index].clone();
                    let is_selected = selected.as_deref() == Some(key.as_str());
                    let click_key = key.clone();
                    let click_entity = entity.clone();
                    h_flex()
                        .id(("kv-row", index))
                        .h(ROW_HEIGHT)
                        .w_full()
                        .min_w_0()
                        .px_2()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .cursor_pointer()
                        .when(is_selected, |this| this.bg(cx.theme().list_active))
                        .when(!is_selected, |this| {
                            this.hover(|this| this.bg(cx.theme().list_hover))
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .whitespace_nowrap()
                                .child(key),
                        )
                        .on_click(move |_, window, cx| {
                            let _ = click_entity.update(cx, |this, cx| {
                                this.select_key(click_key.clone(), window, cx);
                            });
                        })
                        .into_any_element()
                })
                .collect::<Vec<_>>()
        })
        .track_scroll(&self.scroll)
        .size_full()
        .into_any_element()
    }

    fn render_details(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(key) = self.selected.clone() else {
            return v_flex()
                .id("kv-details-empty")
                .debug_selector(|| "kv-details-empty".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Select a key to inspect its value"),
                )
                .into_any_element();
        };

        let value = self.value.as_ref();
        let type_name = value
            .map(|value| value.type_name.clone())
            .unwrap_or_else(|| "…".to_string());
        let truncated = value.is_some_and(|value| value.truncated);
        let read_only_value = value.is_some_and(|value| !is_string_value(value) || value.truncated);

        let mut header = h_flex()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .gap_2()
            .items_center()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .whitespace_nowrap()
                    .text_sm()
                    .font_semibold()
                    .child(key),
            )
            .child(Tag::secondary().small().child(type_name));

        if let Some(value) = value {
            if let Some(size) = value.size {
                header = header.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(human_bytes(size)),
                );
            }
            if let Some(count) = value.item_count {
                header = header.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("{count} items")),
                );
            }
            if value.truncated {
                header = header.child(Tag::warning().small().child(format!(
                    "truncated at {}",
                    human_bytes(MAX_VALUE_BYTES as u64)
                )));
            }
        }

        let ttl_row = h_flex()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .gap_2()
            .items_start()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("TTL (s)"),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .w(px(110.))
                    .child(Input::new(&self.ttl_input).small().w_full()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Empty keeps the current expiry, -1 clears it."),
            );

        let mut actions = h_flex()
            .flex_shrink_0()
            .gap_2()
            .items_center()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(theme.border)
            .child(div().flex_1().min_w_0());

        if self.value_loading {
            actions = actions.child(Spinner::new().xsmall());
        }
        actions = actions
            .child(
                Button::new("kv-save")
                    .primary()
                    .small()
                    .icon(IconName::Check)
                    .label("Save")
                    .disabled(!self.can_save())
                    .tooltip("Write the editor content back to the key")
                    .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
            )
            .child(
                Button::new("kv-delete")
                    .danger()
                    .small()
                    .icon(Lucide::Trash)
                    .label("Delete")
                    .disabled(self.read_only || read_only_value || value.is_none())
                    .tooltip("Delete the selected key")
                    .on_click(cx.listener(|this, _, window, cx| this.delete(window, cx))),
            );

        v_flex()
            .id("kv-details")
            .debug_selector(|| "kv-details".to_string())
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_x_hidden()
            .bg(theme.background)
            .child(header)
            .when(truncated, |this| {
                this.child(
                    h_flex()
                        .flex_shrink_0()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .items_start()
                        .px_3()
                        .py_1p5()
                        .border_b_1()
                        .border_color(theme.border)
                        .bg(theme.warning.opacity(0.1))
                        .text_xs()
                        .text_color(theme.warning)
                        .child(IconName::TriangleAlert)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child("Truncated — editing disabled to prevent data loss"),
                        ),
                )
            })
            .child(ttl_row)
            .child({
                let viewer: AnyElement = if value.is_some() && (self.read_only || read_only_value) {
                    let raw = self.value_editor.read(cx).value().to_string();
                    let language = detect_language(None, None, &raw);
                    let body = format_preview_body(language, &raw);
                    let content = div()
                        .id("kv-value-preview")
                        .debug_selector(|| "kv-value-preview".to_string())
                        .size_full()
                        .min_h_0()
                        .overflow_scroll()
                        .font_family(theme.mono_font_family.clone())
                        .text_xs();
                    let content = match language {
                        Some(language) => content.child(highlight_text(&body, language, &theme)),
                        None => content.child(body),
                    };
                    content.into_any_element()
                } else {
                    Textarea::new(&self.value_editor)
                        .bordered(false)
                        .readonly(self.read_only || read_only_value)
                        .h(relative(1.))
                        .into_any_element()
                };
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .p_2()
                    .child(viewer)
            })
            .child(actions)
            .into_any_element()
    }

    fn render_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let keys = self.render_keys(cx);
        let details = self.render_details(cx);
        let has_more = self.cursor.is_some();

        let mut list = v_flex()
            .size_full()
            .min_h_0()
            .bg(theme.tokens.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .h(px(28.))
                    .w_full()
                    .px_2()
                    .items_center()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(theme.muted_foreground)
                            .child("Keys"),
                    )
                    .child(div().flex_1())
                    .when(self.scanning, |this| this.child(Spinner::new().xsmall())),
            )
            .child(div().flex_1().min_h_0().w_full().child(keys));

        if has_more {
            list = list.child(
                h_flex()
                    .flex_shrink_0()
                    .w_full()
                    .p_2()
                    .items_center()
                    .justify_center()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("kv-load-more")
                            .ghost()
                            .xsmall()
                            .label("Load more")
                            .loading(self.scanning)
                            .disabled(self.scanning)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.scan(false, window, cx)),
                            ),
                    ),
            );
        }

        h_resizable("kv-split")
            .child(
                resizable_panel()
                    .size(px(300.))
                    .size_range(px(60.)..px(520.))
                    .child(list),
            )
            .child(
                resizable_panel()
                    .size_range(px(60.)..Pixels::MAX)
                    .child(details),
            )
            .into_any_element()
    }
}

impl Focusable for KvPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<KvPanelEvent> for KvPanel {}
impl EventEmitter<PanelEvent> for KvPanel {}

impl BasePanel for KvPanel {
    fn panel_name(&self) -> &'static str {
        "KvPanel"
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active && self.needs_connect {
            self.needs_connect = false;
            self.connect(window, cx);
        }
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.stop_tasks();
        let id = self.profile.id;
        self.connections
            .update(cx, |manager, _| manager.release_lease(id));
        cx.emit(KvPanelEvent::Closed(id));
    }
}

impl DockPanel for KvPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(SharedString::from(self.profile.name.clone()))
    }

    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().is_dark();
        h_flex()
            .gap_2()
            .items_center()
            .child(service_brand_icon(self.profile.kind, px(16.)))
            .when_some(self.profile.color, |this, color| {
                this.child(connection_color::swatch(color, is_dark))
            })
            .child(self.profile.name.clone())
    }
}

impl Render for KvPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let toolbar = self.render_toolbar(cx);
        let body = self.render_body(cx);
        let banner = self.render_banner(cx);
        let status = self.render_status(cx);

        v_flex()
            .id("kv-panel")
            .debug_selector(|| "kv-panel".to_string())
            .key_context("KvPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .when_some(
                connection_color::accent_bar(self.profile.color, theme.is_dark()),
                |this, bar| this.child(bar),
            )
            .child(toolbar)
            .when_some(banner, |this, banner| this.child(banner))
            .child(
                div()
                    .id("kv-body")
                    .debug_selector(|| "kv-body".to_string())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(body),
            )
            .child(status)
    }
}

impl KvPanel {
    fn render_banner(&self, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        if self.missing {
            return Some(
                h_flex()
                    .gap_2()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .flex_shrink_0()
                    .bg(theme.danger.opacity(0.1))
                    .text_sm()
                    .text_color(theme.danger)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child("This connection profile was deleted."),
                    )
                    .into_any_element(),
            );
        }
        match self.session_status(cx) {
            ConnectionStatus::Failed(message) => Some(
                h_flex()
                    .gap_2()
                    .items_start()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .flex_shrink_0()
                    .bg(theme.danger.opacity(0.1))
                    .border_b_1()
                    .border_color(theme.danger)
                    .child(IconName::TriangleAlert)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(theme.danger)
                            .child(message),
                    )
                    .into_any_element(),
            ),
            ConnectionStatus::Connecting => Some(
                h_flex()
                    .gap_2()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_1p5()
                    .flex_shrink_0()
                    .bg(theme.secondary.opacity(0.4))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(Spinner::new().xsmall())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("Connecting to {}…", self.profile.name)),
                    )
                    .into_any_element(),
            ),
            ConnectionStatus::Idle | ConnectionStatus::Ready => None,
        }
    }

    fn render_status(&self, cx: &App) -> AnyElement {
        let theme = cx.theme().clone();
        let mut strip = h_flex()
            .id("kv-status")
            .debug_selector(|| "kv-status".to_string())
            .gap_2()
            .items_center()
            .px_2()
            .h(px(26.))
            .w_full()
            .flex_shrink_0()
            .overflow_hidden()
            .bg(theme.secondary.opacity(0.5))
            .border_t_1()
            .border_color(theme.border)
            .text_xs();

        if let Some(status) = &self.status {
            let color = if status.is_error {
                theme.danger
            } else {
                theme.muted_foreground
            };
            strip = strip.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(color)
                    .child(status.text.clone()),
            );
        } else {
            let text = match self.session_status(cx) {
                ConnectionStatus::Ready => "Ready".to_string(),
                ConnectionStatus::Connecting => "Connecting…".to_string(),
                ConnectionStatus::Idle => "Not connected".to_string(),
                ConnectionStatus::Failed(_) => "Not connected".to_string(),
            };
            strip = strip.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(text),
            );
        }

        strip
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(theme.muted_foreground)
                    .child(format!("db{}", self.db_index)),
            )
            .into_any_element()
    }
}

/// Whether the value can be edited through the provider.
fn is_string_value(value: &KvValue) -> bool {
    value.type_name == "string" && matches!(value.value, CellValue::Text(_) | CellValue::Other(_))
}

/// Plain text form of a value for the editor or the read-only preview.
fn value_text(value: &KvValue) -> String {
    match &value.value {
        CellValue::Text(text) | CellValue::Other(text) => text.to_string(),
        CellValue::Bytes(bytes) => format!("<{} bytes>", bytes.len()),
        other => other.to_string(),
    }
}

/// Parses the TTL field into a [`KvTtl`] policy.
fn parse_ttl(input: &str) -> Result<KvTtl, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(KvTtl::Keep);
    }
    if trimmed.eq_ignore_ascii_case("persist") {
        return Ok(KvTtl::Persist);
    }
    let seconds: i64 = trimmed
        .parse()
        .map_err(|_| "TTL must be a whole number of seconds".to_string())?;
    if seconds <= 0 {
        Ok(KvTtl::Persist)
    } else {
        Ok(KvTtl::ExpireIn(seconds as u64))
    }
}

/// Service kinds served by [`KvPanel`].
pub fn is_kv_kind(kind: ServiceKind) -> bool {
    kind == ServiceKind::Redis
}

#[cfg(test)]
mod tests {
    use super::{is_kv_kind, is_string_value, parse_ttl, value_text};
    use kestrel_core::{CellValue, KvTtl, KvValue, ServiceKind};

    #[test]
    fn only_redis_uses_the_kv_panel() {
        assert!(is_kv_kind(ServiceKind::Redis));
        for kind in ServiceKind::ALL {
            if kind != ServiceKind::Redis {
                assert!(!is_kv_kind(kind), "{kind:?} must not use the KV panel");
            }
        }
    }

    #[test]
    fn ttl_field_parses_into_a_policy() {
        assert_eq!(parse_ttl(""), Ok(KvTtl::Keep));
        assert_eq!(parse_ttl("  "), Ok(KvTtl::Keep));
        assert_eq!(parse_ttl("persist"), Ok(KvTtl::Persist));
        assert_eq!(parse_ttl("-1"), Ok(KvTtl::Persist));
        assert_eq!(parse_ttl("0"), Ok(KvTtl::Persist));
        assert_eq!(parse_ttl("60"), Ok(KvTtl::ExpireIn(60)));
        assert!(parse_ttl("soon").is_err());
    }

    #[test]
    fn non_string_values_are_read_only() {
        let text = KvValue::new(CellValue::text("hello"), "string");
        assert!(is_string_value(&text));
        assert_eq!(value_text(&text), "hello");

        let hash = KvValue::new(CellValue::text("{}"), "hash");
        assert!(!is_string_value(&hash));

        let binary = KvValue::new(
            CellValue::Bytes(std::sync::Arc::from(&[1u8, 2, 3][..])),
            "string",
        );
        assert!(!is_string_value(&binary));
        assert_eq!(value_text(&binary), "<3 bytes>");
    }
}

#[cfg(test)]
mod panel_tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use gpui_kit::component::Root;
    use gpui_kit::component::dock::BasePanel as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext, px};
    use kestrel_core::{
        AuthMethod, CellValue, ConnectionProfile, ConnectionProvider, CoreResult, Environment,
        KeyScanPage, KeyValueProvider, KvDatabase, KvTtl, KvValue, ProviderFactory, SecretKey,
        SecretStore, ServiceKind,
    };
    use uuid::Uuid;

    use super::KvPanel;
    use crate::connections::{ConnectionManager, ConnectionStatus};
    use crate::panels::test_support;
    use crate::session::SavedTab;
    use crate::state::ProfilesModel;

    /// Redis stand-in that serves two keys and one JSON value.
    struct FakeKv {
        profile: ConnectionProfile,
        scans: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ConnectionProvider for FakeKv {
        fn id(&self) -> Uuid {
            self.profile.id
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::Redis
        }

        fn read_only(&self) -> bool {
            self.profile.read_only
        }

        async fn test_connection(&self) -> CoreResult<()> {
            Ok(())
        }

        async fn disconnect(&self) -> CoreResult<()> {
            Ok(())
        }

        fn as_kv(self: Arc<Self>) -> Option<Arc<dyn KeyValueProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl KeyValueProvider for FakeKv {
        async fn list_databases(&self) -> CoreResult<Vec<KvDatabase>> {
            Ok(vec![
                KvDatabase {
                    index: 0,
                    keys: Some(2),
                },
                KvDatabase {
                    index: 1,
                    keys: Some(0),
                },
                KvDatabase {
                    index: 2,
                    keys: Some(2),
                },
            ])
        }

        async fn for_database(&self, _index: u32) -> CoreResult<Arc<dyn KeyValueProvider>> {
            Ok(Arc::new(FakeKv {
                profile: self.profile.clone(),
                scans: self.scans.clone(),
            }))
        }

        async fn scan(
            &self,
            _pattern: &str,
            _cursor: Option<String>,
            _limit: usize,
        ) -> CoreResult<KeyScanPage> {
            self.scans.fetch_add(1, Ordering::SeqCst);
            Ok(KeyScanPage {
                keys: vec!["user:1".to_string(), "user:2".to_string()],
                cursor: None,
            })
        }

        async fn get(&self, _key: &str, _max_bytes: Option<usize>) -> CoreResult<Option<KvValue>> {
            Ok(Some(KvValue {
                value: CellValue::text(r#"{"name":"kestrel","roles":["admin"]}"#),
                ttl_secs: Some(60),
                type_name: "string".to_string(),
                truncated: false,
                size: Some(37),
                item_count: None,
            }))
        }

        async fn set(&self, _key: &str, _value: String, _ttl: KvTtl) -> CoreResult<()> {
            Ok(())
        }

        async fn delete(&self, keys: &[String]) -> CoreResult<u64> {
            Ok(keys.len() as u64)
        }
    }

    struct FakeKvFactory {
        scans: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ProviderFactory for FakeKvFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Redis
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(FakeKv {
                profile: profile.clone(),
                scans: self.scans.clone(),
            }))
        }
    }

    fn profile() -> ConnectionProfile {
        ConnectionProfile::new(
            "cache",
            ServiceKind::Redis,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: String::new(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        )
    }

    fn build_panel(
        cx: &mut TestAppContext,
    ) -> (Entity<KvPanel>, Arc<AtomicUsize>, &mut VisualTestContext) {
        let scans = Arc::new(AtomicUsize::new(0));
        cx.executor().allow_parking();
        cx.update(|cx| {
            test_support::install_services(
                cx,
                Arc::new(FakeKvFactory {
                    scans: scans.clone(),
                }),
            )
        });

        let captured: Rc<RefCell<Option<Entity<KvPanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profile = profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| KvPanel::new(profile, profiles, connections, window, cx));
            capture.borrow_mut().replace(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the KV panel");
        (panel, scans, vcx)
    }

    fn settle(cx: &mut VisualTestContext, mut ready: impl FnMut(&mut VisualTestContext) -> bool) {
        for _ in 0..600 {
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cx.run_until_parked();
        assert!(ready(cx), "the KV panel did not settle");
    }

    #[gpui_kit::test]
    fn panel_scans_keys_edits_values_and_keeps_a_single_toolbar_row(cx: &mut TestAppContext) {
        let (panel, scans, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.keys.len() == 2)
        });
        assert_eq!(scans.load(Ordering::SeqCst), 1, "one scan per database");

        vcx.update(|window, cx| window.render_frame(cx));
        let toolbar = vcx
            .debug_bounds("kv-toolbar")
            .expect("the toolbar records its bounds");
        assert!(
            toolbar.size.height <= px(44.),
            "the KV toolbar must stay a single 40px row, got {:?}",
            toolbar.size.height
        );
        assert!(
            vcx.debug_bounds("kv-body").is_some(),
            "the body renders below the toolbar"
        );
        let select = vcx
            .debug_bounds("kv-db-select")
            .expect("the database select records its bounds");
        assert!(
            (select.center().y - toolbar.center().y).as_f32().abs() <= 1.0,
            "the database select must be vertically centered in the toolbar"
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_key("user:1".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.value.is_some())
        });

        let text = panel.read_with(vcx, |panel, cx| {
            panel.value_editor.read(cx).value().to_string()
        });
        assert!(
            text.contains("\n  \"name\": \"kestrel\""),
            "valid JSON is pretty printed, got {text:?}"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel
                .ttl_input
                .read(cx)
                .value()
                .to_string()),
            "60"
        );
        assert!(
            panel.read_with(vcx, |panel, _| panel.can_save()),
            "a connected writable string value can be saved"
        );
    }

    #[gpui_kit::test]
    fn truncated_string_values_cannot_be_saved(cx: &mut TestAppContext) {
        let (panel, _scans, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.keys.len() == 2)
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_key("user:1".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.value.is_some())
        });
        assert!(
            panel.read_with(vcx, |panel, _| panel.can_save()),
            "the writable connection can save an untruncated string"
        );

        vcx.update(|_window, cx| {
            panel.update(cx, |panel, cx| {
                panel
                    .value
                    .as_mut()
                    .expect("the key loaded a value")
                    .truncated = true;
                cx.notify();
            });
        });
        assert!(
            !panel.read_with(vcx, |panel, _| panel.can_save()),
            "a truncated string value must never overwrite the full Redis value"
        );
    }

    #[gpui_kit::test]
    fn restored_panel_preserves_db_index_across_the_first_connect(cx: &mut TestAppContext) {
        let scans = Arc::new(AtomicUsize::new(0));
        cx.executor().allow_parking();
        cx.update(|cx| {
            test_support::install_services(
                cx,
                Arc::new(FakeKvFactory {
                    scans: scans.clone(),
                }),
            )
        });

        let captured: Rc<RefCell<Option<Entity<KvPanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profile = profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel =
                cx.new(|cx| KvPanel::restored(profile, profiles, connections, 2, window, cx));
            capture.borrow_mut().replace(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the KV panel");
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());

        vcx.run_until_parked();
        assert_eq!(
            connections.read_with(vcx, |manager, _| manager.status(id)),
            ConnectionStatus::Idle,
            "building a restored panel must not connect"
        );
        assert_eq!(
            connections.read_with(vcx, |manager, _| manager.lease_count(id)),
            1
        );
        assert_eq!(scans.load(Ordering::SeqCst), 0);
        assert_eq!(panel.read_with(vcx, |panel, _| panel.db_index), 2);
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.saved_tab(cx)),
            SavedTab::Kv {
                connection_id: id,
                db_index: 2
            }
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.set_active(true, window, cx));
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.keys.len() == 2 && !panel.databases_loading && !panel.scanning
            })
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.db_index),
            2,
            "the first connect must preserve the restored database index"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.saved_tab(cx)),
            SavedTab::Kv {
                connection_id: id,
                db_index: 2
            }
        );
    }
}
