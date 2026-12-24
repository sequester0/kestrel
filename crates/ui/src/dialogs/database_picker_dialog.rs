//! Selective database visibility picker.
//!
//! The pure selection logic lives in [`DatabasePickerState`] so it can be unit-tested without a
//! window. The dialog view loads the server's database list through the shared
//! [`ConnectionManager`] and persists only the connection profile's `visible_databases` field.

use std::collections::BTreeSet;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogClose, DialogFooter, DialogId};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, Theme, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::ConnectionProfile;
use uuid::Uuid;

use crate::connections::{CatalogScope, ConnectionEvent, ConnectionManager, Loadable};
use crate::explorer::default_database;
use crate::state::ProfilesModel;

/// Case-insensitive name ordering with a case-sensitive tie-break.
fn compare_names(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| left.cmp(right))
}

/// Pure selection state of the visible-databases dialog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DatabasePickerState {
    /// Server database names, sorted.
    pub names: Vec<String>,
    /// The database the connection opens on; it is always visible and cannot be unchecked.
    pub default: Option<String>,
    /// Checked server databases.
    pub checked: BTreeSet<String>,
    /// Saved database names the server no longer lists.
    pub unavailable: BTreeSet<String>,
}

impl DatabasePickerState {
    /// Builds picker state from a profile and the server's database list.
    ///
    /// `None` selects every server database; `Some` selects the listed databases plus the
    /// default database (always visible). Saved names missing from `server_names` are kept in
    /// `unavailable` so applying the dialog does not lose offline databases.
    pub fn from_profile(
        profile: &ConnectionProfile,
        server_names: &[String],
        default_db: Option<&str>,
    ) -> Self {
        let mut names = server_names.to_vec();
        names.sort_by(|left, right| compare_names(left, right));
        let default = default_db
            .map(str::to_string)
            .filter(|database| names.iter().any(|name| name == database));
        let mut checked = BTreeSet::new();
        let mut unavailable = BTreeSet::new();

        match &profile.visible_databases {
            None => {
                checked.extend(names.iter().cloned());
            }
            Some(listed) => {
                for name in listed {
                    if names.iter().any(|server| server == name) {
                        checked.insert(name.clone());
                    } else {
                        unavailable.insert(name.clone());
                    }
                }
                if let Some(default) = &default {
                    checked.insert(default.clone());
                }
            }
        }

        Self {
            names,
            default,
            checked,
            unavailable,
        }
    }

    /// Toggles one server database. The default database never unchecks.
    pub fn toggle(&mut self, name: &str) {
        if self.default.as_deref() == Some(name) {
            return;
        }
        if !self.names.iter().any(|server| server == name) {
            return;
        }
        if !self.checked.remove(name) {
            self.checked.insert(name.to_string());
        }
    }

    /// Selects every server database, which makes the result `None` (show all, including future
    /// databases).
    pub fn select_all(&mut self) {
        self.checked = self.names.iter().cloned().collect();
    }

    /// Leaves only the default database visible and drops saved offline names.
    pub fn select_default_only(&mut self) {
        self.checked.clear();
        if let Some(default) = &self.default {
            self.checked.insert(default.clone());
        }
        self.unavailable.clear();
    }

    /// Server databases matching `query`, case-insensitively.
    pub fn filtered(&self, query: &str) -> Vec<&String> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return self.names.iter().collect();
        }
        self.names
            .iter()
            .filter(|name| name.to_lowercase().contains(&needle))
            .collect()
    }

    /// Number of checked server databases.
    pub fn selected_count(&self) -> usize {
        self.checked.len()
    }

    /// Number of databases listed by the server.
    pub fn total_count(&self) -> usize {
        self.names.len()
    }

    /// The profile's new `visible_databases` value.
    ///
    /// Returns `None` when every server database is checked, otherwise the checked databases
    /// plus the saved unavailable names so offline databases are not lost on apply.
    pub fn result(&self) -> Option<Vec<String>> {
        if self.names.iter().all(|name| self.checked.contains(name)) {
            return None;
        }
        let mut result: Vec<String> = self
            .checked
            .iter()
            .chain(self.unavailable.iter())
            .cloned()
            .collect();
        result.sort_by(|left, right| compare_names(left, right));
        result.dedup();
        Some(result)
    }
}

/// Dialog view for choosing which databases the explorer shows.
pub struct DatabasePickerDialogView {
    connection_id: Uuid,
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    search: Entity<InputState>,
    state: Option<DatabasePickerState>,
    saving: bool,
    save_error: Option<String>,
    dialog_id: Option<DialogId>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl DatabasePickerDialogView {
    /// Builds the picker and requests the database list of `connection_id`.
    pub fn new(
        connection_id: Uuid,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search databases…"));
        let focus_handle = cx.focus_handle();
        let mut this = Self {
            connection_id,
            profiles,
            connections: connections.clone(),
            search,
            state: None,
            saving: false,
            save_error: None,
            dialog_id: None,
            focus_handle,
            _subscriptions: Vec::new(),
        };

        this._subscriptions.push(cx.subscribe_in(
            &this.search,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(
                    event,
                    InputEvent::PressEnter {
                        secondary: false,
                        ..
                    }
                ) {
                    this.apply(window, cx);
                }
            },
        ));
        this._subscriptions.push(cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ConnectionEvent, _, cx| {
                let relevant = match event {
                    ConnectionEvent::StateChanged(id) => *id == this.connection_id,
                    ConnectionEvent::CatalogChanged(id, scope) => {
                        *id == this.connection_id
                            && matches!(scope, CatalogScope::All | CatalogScope::Databases)
                    }
                };
                if relevant {
                    this.sync_state(cx);
                    cx.notify();
                }
            },
        ));

        connections.update(cx, |manager, cx| manager.load_databases(connection_id, cx));
        this.sync_state(cx);
        this
    }

    /// Creates the picker state once the server database list is loaded.
    fn sync_state(&mut self, cx: &App) {
        if self.state.is_some() {
            return;
        }
        let names = self
            .connections
            .read(cx)
            .catalog(self.connection_id)
            .and_then(|catalog| match catalog.databases() {
                Loadable::Loaded(names, _) => Some(names.clone()),
                Loadable::NotLoaded | Loadable::Loading | Loadable::Failed(_) => None,
            });
        let Some(names) = names else {
            return;
        };
        let Some(profile) = self.profiles.read(cx).profile(self.connection_id).cloned() else {
            return;
        };
        let default = default_database(&profile, &names).map(str::to_string);
        self.state = Some(DatabasePickerState::from_profile(
            &profile,
            &names,
            default.as_deref(),
        ));
    }

    /// Re-requests the database list after a failed load.
    fn retry(&mut self, cx: &mut Context<Self>) {
        self.state = None;
        let connection_id = self.connection_id;
        self.connections.update(cx, |manager, cx| {
            manager.refresh(connection_id, CatalogScope::Databases, cx);
        });
        cx.notify();
    }

    /// Saves the selection into the current profile and closes the dialog on success.
    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(state) = self.state.as_ref() else {
            return;
        };
        let visible_databases = state.result();
        let Some(mut profile) = self.profiles.read(cx).profile(self.connection_id).cloned() else {
            return;
        };
        profile.visible_databases = visible_databases;

        self.saving = true;
        self.save_error = None;
        cx.notify();

        let task = self
            .profiles
            .update(cx, |model, cx| model.save(profile, None, cx));
        let dialog_id = self.dialog_id;
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| match task.await {
            Ok(()) => {
                let _ = window_handle.update(cx, |_, window, cx| match dialog_id {
                    Some(id) => window.close_dialog_by_id(id, cx),
                    None => window.close_dialog(cx),
                });
                let _ = this.update(cx, |this, cx| {
                    this.saving = false;
                    cx.notify();
                });
            }
            Err(err) => {
                let message = err.to_string();
                let _ = this.update(cx, |this, cx| {
                    this.saving = false;
                    this.save_error = Some(message);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn render_picker(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(state) = self.state.clone() else {
            return div().into_any_element();
        };
        let query = self.search.read(cx).value().to_string();
        let filtered = state.filtered(&query);

        let mut list = v_flex()
            .id("database-picker-list")
            .debug_selector(|| "database-picker-list".to_string())
            .w_full()
            .min_w_0()
            .max_h(px(280.))
            .overflow_y_scroll()
            .gap_1()
            .pr_1();
        if filtered.is_empty() {
            list = list.child(
                div()
                    .py_3()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No databases match."),
            );
        }
        for name in filtered {
            let is_default = state.default.as_deref() == Some(name.as_str());
            let checked = state.checked.contains(name);
            let checkbox_id = format!("database-picker-{name}");
            let name_for_toggle = name.clone();
            list = list.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        Checkbox::new(checkbox_id)
                            .checked(checked)
                            .disabled(is_default)
                            .label(name.clone())
                            .on_change(cx.listener(move |this, _, _, cx| {
                                if let Some(state) = &mut this.state {
                                    state.toggle(&name_for_toggle);
                                }
                                cx.notify();
                            })),
                    )
                    .when(is_default, |this| {
                        this.child(Tag::secondary().small().child("default"))
                    }),
            );
        }

        let selected = state.selected_count();
        let total = state.total_count();
        let controls = h_flex()
            .w_full()
            .items_center()
            .gap_2()
            .child(
                Button::new("database-picker-all")
                    .small()
                    .outline()
                    .label("All databases")
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(state) = &mut this.state {
                            state.select_all();
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("database-picker-default-only")
                    .small()
                    .outline()
                    .label("Default only")
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(state) = &mut this.state {
                            state.select_default_only();
                        }
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{selected} of {total} selected")),
            );

        v_flex()
            .w_full()
            .min_w_0()
            .gap_3()
            .child(Input::new(&self.search).small().w_full().cleanable(true))
            .child(controls)
            .child(list)
            .into_any_element()
    }
}

impl Focusable for DatabasePickerDialogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DatabasePickerDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let databases = self
            .connections
            .read(cx)
            .catalog(self.connection_id)
            .map(|catalog| catalog.databases().clone());

        let body: AnyElement = match databases {
            Some(Loadable::Failed(message)) => v_flex()
                .id("database-picker-error")
                .debug_selector(|| "database-picker-error".to_string())
                .w_full()
                .items_center()
                .gap_2()
                .py_6()
                .child(div().text_sm().text_color(theme.danger).child(message))
                .child(
                    Button::new("database-picker-retry")
                        .small()
                        .outline()
                        .label("Retry")
                        .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                )
                .into_any_element(),
            Some(Loadable::Loaded(..)) if self.state.is_some() => self.render_picker(&theme, cx),
            _ => h_flex()
                .id("database-picker-loading")
                .debug_selector(|| "database-picker-loading".to_string())
                .w_full()
                .items_center()
                .justify_center()
                .gap_2()
                .py_6()
                .child(Spinner::new().xsmall())
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Loading databases…"),
                )
                .into_any_element(),
        };

        v_flex()
            .id("database-picker-dialog")
            .debug_selector(|| "database-picker-dialog".to_string())
            .gap_3()
            .p_1()
            .w_full()
            .min_w_0()
            .child(body)
            .when_some(self.save_error.clone(), |this, error| {
                this.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .p_3()
                        .rounded(theme.radius)
                        .bg(theme.danger.opacity(0.1))
                        .text_sm()
                        .text_color(theme.danger)
                        .child(error),
                )
            })
    }
}

/// Opens the visible-databases picker for `connection_id`.
pub fn open_database_picker_dialog(
    connection_id: Uuid,
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    window: &mut Window,
    cx: &mut App,
) {
    let view = cx
        .new(|cx| DatabasePickerDialogView::new(connection_id, profiles, connections, window, cx));
    let dialog_view = view.clone();

    let dialog_id = window.open_dialog(cx, move |dialog, _window, cx| {
        let apply_view = dialog_view.clone();
        let saving = apply_view.read(cx).saving;
        dialog
            .title("Visible Databases")
            .w(px(480.))
            .child(apply_view.clone())
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().trigger(|button| button.label("Cancel")))
                    .child(
                        Button::new("database-picker-apply")
                            .primary()
                            .label("Apply")
                            .loading(saving)
                            .disabled(saving)
                            .on_click(move |_, window, cx| {
                                apply_view.update(cx, |this, cx| this.apply(window, cx));
                            }),
                    ),
            )
    });

    view.update(cx, |this, _| this.dialog_id = Some(dialog_id));
}

#[cfg(test)]
mod tests {
    use super::DatabasePickerState;
    use kestrel_core::{AuthMethod, ConnectionProfile, Environment, SecretKey, ServiceKind};
    use uuid::Uuid;

    fn profile(visible_databases: Option<Vec<&str>>) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "local",
            ServiceKind::Postgres,
            Environment::Dev,
            "localhost",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.visible_databases =
            visible_databases.map(|names| names.into_iter().map(str::to_string).collect());
        profile
    }

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn no_filter_selects_all_and_returns_none() {
        let state = DatabasePickerState::from_profile(
            &profile(None),
            &names(&["postgres", "analytics"]),
            Some("postgres"),
        );
        assert_eq!(state.selected_count(), 2);
        assert_eq!(state.total_count(), 2);
        assert_eq!(state.result(), None);
        assert_eq!(
            state.names,
            vec!["analytics".to_string(), "postgres".to_string()],
            "server names are sorted"
        );
    }

    #[test]
    fn select_all_returns_none_and_never_unchecks_the_default() {
        let mut state = DatabasePickerState::from_profile(
            &profile(Some(vec!["analytics"])),
            &names(&["postgres", "analytics", "app"]),
            Some("postgres"),
        );
        assert_eq!(state.selected_count(), 2);
        state.toggle("postgres");
        assert!(
            state.checked.contains("postgres"),
            "the default database cannot be unchecked"
        );
        state.toggle("analytics");
        assert_eq!(state.result(), Some(vec!["postgres".to_string()]));
        state.select_all();
        assert_eq!(state.result(), None);
        assert_eq!(state.selected_count(), 3);
    }

    #[test]
    fn unavailable_saved_databases_are_preserved_until_default_only() {
        let mut state = DatabasePickerState::from_profile(
            &profile(Some(vec!["analytics", "offline"])),
            &names(&["postgres", "analytics", "app", "archive"]),
            Some("postgres"),
        );
        assert!(state.unavailable.contains("offline"));
        assert_eq!(
            state.result(),
            Some(vec![
                "analytics".to_string(),
                "offline".to_string(),
                "postgres".to_string(),
            ])
        );

        state.toggle("app");
        assert_eq!(
            state.result(),
            Some(vec![
                "analytics".to_string(),
                "app".to_string(),
                "offline".to_string(),
                "postgres".to_string(),
            ]),
            "toggling a server database keeps saved offline names"
        );
        state.toggle("archive");
        assert_eq!(
            state.result(),
            None,
            "checking every server database means show all, including future databases"
        );

        state.toggle("archive");
        state.select_default_only();
        assert!(state.unavailable.is_empty());
        assert_eq!(
            state.result(),
            Some(vec!["postgres".to_string()]),
            "default only drops unavailable names too"
        );
    }

    #[test]
    fn default_only_on_an_unrestricted_profile_keeps_only_the_default() {
        let mut state = DatabasePickerState::from_profile(
            &profile(None),
            &names(&["app", "postgres"]),
            Some("postgres"),
        );
        state.select_default_only();
        assert_eq!(state.result(), Some(vec!["postgres".to_string()]));
    }

    #[test]
    fn filtering_does_not_change_the_checked_set() {
        let mut state = DatabasePickerState::from_profile(
            &profile(Some(vec!["analytics", "app"])),
            &names(&["postgres", "analytics", "app", "archive"]),
            Some("postgres"),
        );
        let before = state.checked.clone();
        let filtered = state.filtered("AR");
        let labels: Vec<_> = filtered.iter().map(|name| name.as_str()).collect();
        assert_eq!(labels, vec!["archive"]);
        assert_eq!(state.checked, before);
        assert_eq!(state.selected_count(), 3);

        state.toggle("archive");
        assert_eq!(state.selected_count(), 4);
        assert_eq!(state.result(), None);
    }
}
