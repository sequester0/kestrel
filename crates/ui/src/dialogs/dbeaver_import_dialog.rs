//! Import connections from DBeaver.
//!
//! The pure selection state lives in [`DBeaverImportState`] so duplicate detection and default
//! selection can be unit-tested without a window. The view scans the local DBeaver workspace or
//! a `.dbp` export archive off the UI thread, previews the imported profiles, and hands the
//! chosen profiles plus their plaintext secrets to the caller for persistence.

use std::collections::BTreeSet;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogFooter, DialogId};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, Theme, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::import::dbeaver;
use kestrel_core::{
    AuthMethod, ConnectionProfile, ImportReport, ImportedConnection, SkippedConnection,
};

use crate::env_style;
use crate::icons::{self, Lucide};
use crate::runtime;

/// Callback receiving the selected imported connections and their plaintext secrets.
pub type DBeaverImportCallback =
    Rc<dyn Fn(Vec<(ConnectionProfile, Option<String>)>, &mut Window, &mut App)>;

/// Whether `imported` matches an existing profile by name or endpoint identity.
fn is_duplicate(imported: &ConnectionProfile, existing: &[ConnectionProfile]) -> bool {
    existing.iter().any(|candidate| {
        candidate.name.eq_ignore_ascii_case(imported.name.as_str())
            || (candidate.kind == imported.kind
                && candidate.host.to_lowercase() == imported.host.to_lowercase()
                && candidate.port == imported.port
                && candidate.database == imported.database)
    })
}

/// Pure selection state of the DBeaver import dialog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DBeaverImportState {
    /// Parsed import report, once a scan or file import finished.
    pub report: Option<ImportReport>,
    /// Indices of imported connections currently selected for import.
    pub selected: BTreeSet<usize>,
    /// Indices of imported connections that already exist in Kestrel.
    pub duplicates: BTreeSet<usize>,
    /// Indices of imported connections that cannot be saved until a username is supplied.
    pub needs_username: BTreeSet<usize>,
}

impl DBeaverImportState {
    /// Creates empty import state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs a fresh report, marking duplicates against `existing`.
    ///
    /// Every non-duplicate connection is selected by default; duplicates and connections missing
    /// a required username stay unchecked so they cannot fail validation during batch import.
    pub fn set_report(&mut self, report: ImportReport, existing: &[ConnectionProfile]) {
        self.duplicates = report
            .imported
            .iter()
            .enumerate()
            .filter_map(|(index, imported)| {
                is_duplicate(&imported.profile, existing).then_some(index)
            })
            .collect();
        self.needs_username = report
            .imported
            .iter()
            .enumerate()
            .filter_map(|(index, imported)| {
                let missing_username = matches!(
                    &imported.profile.auth,
                    AuthMethod::Credentials { username, .. } if username.trim().is_empty()
                ) && !imported.profile.kind.allows_empty_username();
                missing_username.then_some(index)
            })
            .collect();
        self.selected = (0..report.imported.len())
            .filter(|index| {
                !self.duplicates.contains(index) && !self.needs_username.contains(index)
            })
            .collect();
        self.report = Some(report);
    }

    /// The installed report, if any.
    pub fn report(&self) -> Option<&ImportReport> {
        self.report.as_ref()
    }

    /// Number of imported connections in the report.
    pub fn total_count(&self) -> usize {
        self.report
            .as_ref()
            .map(|report| report.imported.len())
            .unwrap_or(0)
    }

    /// Whether the connection at `index` is selected.
    pub fn is_selected(&self, index: usize) -> bool {
        self.selected.contains(&index)
    }

    /// Whether the connection at `index` already exists in Kestrel.
    pub fn is_duplicate(&self, index: usize) -> bool {
        self.duplicates.contains(&index)
    }

    /// Whether the connection at `index` requires a username before it can be saved.
    pub fn needs_username(&self, index: usize) -> bool {
        self.needs_username.contains(&index)
    }

    /// Toggles selection of the connection at `index`, ignoring out-of-range indices.
    pub fn toggle(&mut self, index: usize) {
        if index >= self.total_count() || self.needs_username.contains(&index) {
            return;
        }
        if !self.selected.remove(&index) {
            self.selected.insert(index);
        }
    }

    /// Selects every importable connection, including duplicates.
    pub fn select_all(&mut self) {
        self.selected = (0..self.total_count())
            .filter(|index| !self.needs_username.contains(index))
            .collect();
    }

    /// Clears the selection.
    pub fn select_none(&mut self) {
        self.selected.clear();
    }

    /// Number of selected connections.
    pub fn selected_count(&self) -> usize {
        self.selected.len()
    }

    /// The selected profiles paired with their plaintext secrets, in report order.
    pub fn selected_entries(&self) -> Vec<(ConnectionProfile, Option<String>)> {
        let Some(report) = &self.report else {
            return Vec::new();
        };
        self.selected
            .iter()
            .filter(|index| !self.needs_username.contains(index))
            .filter_map(|index| report.imported.get(*index))
            .map(|imported| (imported.profile.clone(), imported.secret.clone()))
            .collect()
    }
}

/// Human-readable status of how a connection authenticates.
pub fn auth_status_text(imported: &ImportedConnection) -> &'static str {
    match &imported.profile.auth {
        AuthMethod::WindowsAuth => "Windows Auth",
        AuthMethod::Credentials { .. } | AuthMethod::ApiToken { .. } if imported.has_password => {
            "Password"
        }
        _ => "No password",
    }
}

/// Summary line for connections the importer skipped, including unique driver names.
pub fn skipped_summary_text(skipped: &[SkippedConnection]) -> String {
    let mut drivers = Vec::new();
    for connection in skipped {
        let driver = connection.driver.trim();
        if !driver.is_empty() && !drivers.contains(&driver) {
            drivers.push(driver);
        }
    }
    if drivers.is_empty() {
        drivers.push("unknown");
    }
    format!(
        "{} skipped (unsupported in Kestrel): {}",
        skipped.len(),
        drivers.join(", ")
    )
}

fn auth_pill(imported: &ImportedConnection) -> Tag {
    match auth_status_text(imported) {
        "Windows Auth" => Tag::secondary(),
        "Password" => Tag::success(),
        _ => Tag::warning(),
    }
    .outline()
    .small()
    .child(auth_status_text(imported))
}

/// Dialog view for scanning DBeaver and choosing connections to import.
pub struct DBeaverImportDialogView {
    existing_profiles: Vec<ConnectionProfile>,
    state: DBeaverImportState,
    loading: bool,
    error: Option<String>,
    on_import: DBeaverImportCallback,
    dialog_id: Option<DialogId>,
    focus_handle: FocusHandle,
}

impl DBeaverImportDialogView {
    /// Builds an empty import dialog bound to the current profiles.
    pub fn new(
        existing_profiles: impl AsRef<[ConnectionProfile]>,
        on_import: impl Fn(Vec<(ConnectionProfile, Option<String>)>, &mut Window, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_callback(existing_profiles.as_ref().to_vec(), Rc::new(on_import), cx)
    }

    fn new_with_callback(
        existing_profiles: Vec<ConnectionProfile>,
        on_import: DBeaverImportCallback,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            existing_profiles,
            state: DBeaverImportState::new(),
            loading: false,
            error: None,
            on_import,
            dialog_id: None,
            focus_handle: cx.focus_handle(),
        }
    }

    /// Installs a report immediately, primarily for tests and callers with a preloaded report.
    pub fn load_report(&mut self, report: ImportReport, cx: &mut Context<Self>) {
        self.state.set_report(report, &self.existing_profiles);
        self.loading = false;
        self.error = None;
        cx.notify();
    }

    /// Current selection state.
    pub fn state(&self) -> &DBeaverImportState {
        &self.state
    }

    fn close(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.dialog_id {
            Some(id) => window.close_dialog_by_id(id, cx),
            None => window.close_dialog(cx),
        }
    }

    fn scan_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.error = None;
        self.state = DBeaverImportState::default();
        cx.notify();

        let task = runtime::spawn_blocking_io(cx, dbeaver::import_from_local_dbeaver);
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                this.loading = false;
                match result {
                    Ok(report) => {
                        this.state.set_report(report, &this.existing_profiles);
                        this.error = None;
                    }
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from("Select DBeaver .dbp export")),
        });
        cx.spawn_in(window, async move |this, cx| {
            let paths = match receiver.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        this.error = Some(format!("Could not open the file picker: {error}"));
                        cx.notify();
                    });
                    return;
                }
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };

            let task = this.update_in(cx, |this, _window, cx| {
                if this.loading {
                    return None;
                }
                this.loading = true;
                this.error = None;
                this.state = DBeaverImportState::default();
                cx.notify();
                Some(runtime::spawn_blocking_io(cx, move || {
                    dbeaver::import_from_dbp_path(&path)
                }))
            });
            let Ok(Some(task)) = task else {
                return;
            };

            let result = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                this.loading = false;
                match result {
                    Ok(report) => {
                        this.state.set_report(report, &this.existing_profiles);
                        this.error = None;
                    }
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading || self.state.selected_count() == 0 {
            return;
        }
        let entries = self.state.selected_entries();
        let callback = self.on_import.clone();
        callback(entries, window, cx);
        self.close(window, cx);
    }

    fn render_source_bar(
        &self,
        report: Option<&ImportReport>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        h_flex()
            .id("dbeaver-import-source-bar")
            .debug_selector(|| "dbeaver-import-source-bar".to_string())
            .w_full()
            .min_w_0()
            .items_center()
            .gap_2()
            .child(
                Button::new("dbeaver-scan-local")
                    .debug_selector(|| "dbeaver-scan-local".to_string())
                    .outline()
                    .small()
                    .icon(Lucide::RefreshCw)
                    .label("Scan Local DBeaver")
                    .disabled(self.loading)
                    .on_click(cx.listener(|this, _, window, cx| this.scan_local(window, cx))),
            )
            .child(
                Button::new("dbeaver-choose-file")
                    .debug_selector(|| "dbeaver-choose-file".to_string())
                    .outline()
                    .small()
                    .icon(Lucide::Folder)
                    .label("Choose .dbp File…")
                    .disabled(self.loading)
                    .on_click(cx.listener(|this, _, window, cx| this.choose_file(window, cx))),
            )
            .when_some(
                report
                    .map(|report| report.source_label.clone())
                    .filter(|label| !label.is_empty()),
                |this, label| {
                    this.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(label),
                    )
                },
            )
            .into_any_element()
    }

    fn render_report(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(report) = self.state.report.as_ref() else {
            return div().into_any_element();
        };
        let report_snapshot = report.clone();
        let mut content = v_flex().w_full().min_w_0().gap_3();

        if let Some(warning) = &report_snapshot.credentials_warning {
            content = content.child(
                h_flex()
                    .id("dbeaver-credentials-warning")
                    .debug_selector(|| "dbeaver-credentials-warning".to_string())
                    .w_full()
                    .min_w_0()
                    .items_start()
                    .gap_2()
                    .p_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.warning.opacity(0.6))
                    .bg(theme.warning.opacity(0.12))
                    .child(
                        Icon::from(Lucide::TriangleAlert)
                            .small()
                            .text_color(theme.warning),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.warning)
                            .child(warning.clone()),
                    ),
            );
        }

        let selected_count = self.state.selected_count();
        let total_count = self.state.total_count();
        content = content.child(
            h_flex()
                .id("dbeaver-selection-summary")
                .debug_selector(|| "dbeaver-selection-summary".to_string())
                .w_full()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("{selected_count} of {total_count} selected")),
                )
                .child(div().flex_1())
                .child(
                    Button::new("dbeaver-select-all")
                        .debug_selector(|| "dbeaver-select-all".to_string())
                        .ghost()
                        .small()
                        .label("Select All")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.select_all();
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("dbeaver-select-none")
                        .debug_selector(|| "dbeaver-select-none".to_string())
                        .ghost()
                        .small()
                        .label("None")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.select_none();
                            cx.notify();
                        })),
                ),
        );

        let mut list = v_flex()
            .id("dbeaver-import-list")
            .debug_selector(|| "dbeaver-import-list".to_string())
            .w_full()
            .min_w_0()
            .max_h(px(320.))
            .overflow_y_scroll()
            .gap_1()
            .pr_1();
        if report_snapshot.imported.is_empty() {
            list = list.child(
                div()
                    .py_3()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No supported connections were found."),
            );
        }
        for (index, imported) in report_snapshot.imported.iter().enumerate() {
            let selected = self.state.is_selected(index);
            let duplicate = self.state.is_duplicate(index);
            let profile = &imported.profile;
            let mut subtitle = profile.host.clone();
            if let Some(port) = profile.port {
                subtitle.push_str(&format!(":{port}"));
            }
            if let Some(database) = profile
                .database
                .as_deref()
                .filter(|db| !db.trim().is_empty())
            {
                subtitle.push('/');
                subtitle.push_str(database);
            }
            let missing_username = self.state.needs_username(index);
            let row_selector = format!("dbeaver-import-row-{index}");
            let check_selector = format!("dbeaver-import-checkbox-{index}");
            let warning_selector = format!("dbeaver-import-warning-{index}");
            let mut row = h_flex()
                .id(("dbeaver-import-row", index))
                .debug_selector(move || row_selector.clone())
                .w_full()
                .min_w_0()
                .items_center()
                .gap_2()
                .p_2()
                .rounded(theme.radius)
                .when(selected, |this| this.bg(theme.list_active))
                .hover(|this| this.bg(theme.list_hover))
                .child(
                    Checkbox::new(("dbeaver-import-checkbox", index))
                        .checked(selected)
                        .disabled(missing_username)
                        .debug_selector(move || check_selector.clone())
                        .on_change(cx.listener(move |this, _, _, cx| {
                            this.state.toggle(index);
                            cx.notify();
                        })),
                )
                .child(icons::service_brand_icon(profile.kind, px(16.)))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_sm()
                                        .font_medium()
                                        .child(profile.name.clone()),
                                )
                                .child(env_style::tag(profile.environment))
                                .when(duplicate, |this| {
                                    this.child(Tag::warning().outline().small().child("Exists"))
                                })
                                .when(missing_username, |this| {
                                    this.child(Tag::warning().outline().small().child(
                                        "Username required — edit in DBeaver or add manually",
                                    ))
                                }),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(subtitle),
                        )
                        .when(!imported.warnings.is_empty(), |this| {
                            this.child(
                                div()
                                    .id(("dbeaver-import-warning", index))
                                    .debug_selector(move || warning_selector.clone())
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(theme.warning.opacity(0.9))
                                    .child(imported.warnings.join(" · ")),
                            )
                        }),
                )
                .child(auth_pill(imported));
            if duplicate {
                row = row.child(div().w(px(4.)));
            }
            list = list.child(row);
        }
        content = content.child(list);

        if !report_snapshot.skipped.is_empty() {
            content = content.child(
                div()
                    .id("dbeaver-skipped-summary")
                    .debug_selector(|| "dbeaver-skipped-summary".to_string())
                    .w_full()
                    .min_w_0()
                    .p_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.35))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(skipped_summary_text(&report_snapshot.skipped)),
            );
        }

        content.into_any_element()
    }
}

impl Focusable for DBeaverImportDialogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DBeaverImportDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let report = self.state.report.as_ref();
        let mut body = v_flex()
            .id("dbeaver-import-dialog")
            .debug_selector(|| "dbeaver-import-dialog".to_string())
            .w_full()
            .min_w_0()
            .gap_3()
            .child(self.render_source_bar(report, cx));

        if self.loading {
            body = body.child(
                h_flex()
                    .id("dbeaver-import-loading")
                    .debug_selector(|| "dbeaver-import-loading".to_string())
                    .w_full()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .py_6()
                    .child(Spinner::new().small())
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("Scanning DBeaver connections…"),
                    ),
            );
        } else if let Some(error) = self.error.clone() {
            body = body.child(
                h_flex()
                    .id("dbeaver-import-error")
                    .debug_selector(|| "dbeaver-import-error".to_string())
                    .w_full()
                    .min_w_0()
                    .items_start()
                    .gap_2()
                    .p_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.danger.opacity(0.6))
                    .bg(theme.danger.opacity(0.1))
                    .child(
                        Icon::from(Lucide::TriangleAlert)
                            .small()
                            .text_color(theme.danger),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.danger)
                            .child(error),
                    ),
            );
        } else if self.state.report.is_some() {
            body = body.child(self.render_report(&theme, cx));
        } else {
            body = body.child(
                div()
                    .w_full()
                    .min_w_0()
                    .py_4()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(
                        "Scan your local DBeaver workspace or choose a .dbp export file to \
                         preview connections.",
                    ),
            );
        }

        body
    }
}

fn open_dbeaver_import_dialog_inner(
    existing_profiles: Vec<ConnectionProfile>,
    initial_report: Option<ImportReport>,
    on_import: DBeaverImportCallback,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    let view =
        cx.new(|cx| DBeaverImportDialogView::new_with_callback(existing_profiles, on_import, cx));
    if let Some(report) = initial_report {
        view.update(cx, |this, cx| this.load_report(report, cx));
    }
    let dialog_view = view.clone();

    let dialog_id = window.open_dialog(cx, move |dialog, _window, cx| {
        let dialog_view = dialog_view.clone();
        let submit_view = dialog_view.clone();
        let cancel_view = dialog_view.clone();
        let loading = submit_view.read(cx).loading;
        let selected_count = submit_view.read(cx).state.selected_count();
        let can_submit = !loading && selected_count > 0;
        let import_label = format!("Import {selected_count} Connections");
        dialog
            .title("Import from DBeaver")
            .w(px(640.))
            .child(dialog_view)
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("dbeaver-import-cancel")
                            .debug_selector(|| "dbeaver-import-cancel".to_string())
                            .label("Cancel")
                            .on_click(move |_, window, cx| {
                                cancel_view.update(cx, |this, cx| this.close(window, cx));
                            }),
                    )
                    .child(
                        Button::new("dbeaver-import-submit")
                            .debug_selector(|| "dbeaver-import-submit".to_string())
                            .primary()
                            .loading(loading)
                            .label(import_label)
                            .disabled(!can_submit)
                            .on_click(move |_, window, cx| {
                                submit_view.update(cx, |this, cx| this.submit(window, cx));
                            }),
                    ),
            )
    });

    view.update(cx, |this, _| this.dialog_id = Some(dialog_id));
    dialog_id
}

/// Opens the DBeaver import dialog against the current Kestrel profiles.
pub fn open_dbeaver_import_dialog(
    existing_profiles: impl AsRef<[ConnectionProfile]>,
    on_import: impl Fn(Vec<(ConnectionProfile, Option<String>)>, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    open_dbeaver_import_dialog_inner(
        existing_profiles.as_ref().to_vec(),
        None,
        Rc::new(on_import),
        window,
        cx,
    )
}

/// Opens the DBeaver import dialog with a preloaded report, primarily for tests.
pub fn open_dbeaver_import_dialog_with_report(
    existing_profiles: impl AsRef<[ConnectionProfile]>,
    report: ImportReport,
    on_import: impl Fn(Vec<(ConnectionProfile, Option<String>)>, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    open_dbeaver_import_dialog_inner(
        existing_profiles.as_ref().to_vec(),
        Some(report),
        Rc::new(on_import),
        window,
        cx,
    )
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui_kit::component::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext};
    use kestrel_core::{
        AuthMethod, ConnectionProfile, Environment, ImportReport, ImportedConnection, SecretKey,
        ServiceKind, SkippedConnection,
    };
    use uuid::Uuid;

    use super::{
        DBeaverImportState, auth_status_text, open_dbeaver_import_dialog_with_report,
        skipped_summary_text,
    };

    fn profile(
        name: &str,
        kind: ServiceKind,
        environment: Environment,
        host: &str,
        port: u16,
        database: Option<&str>,
    ) -> ConnectionProfile {
        let id = Uuid::new_v4();
        let mut profile = ConnectionProfile::new(
            name,
            kind,
            environment,
            host,
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(id),
            },
        );
        profile.port = Some(port);
        profile.database = database.map(str::to_string);
        profile
    }

    fn imported(profile: ConnectionProfile, secret: Option<&str>) -> ImportedConnection {
        ImportedConnection {
            has_password: secret.is_some(),
            profile,
            secret: secret.map(str::to_string),
            source_id: Uuid::new_v4().to_string(),
            warnings: Vec::new(),
        }
    }

    fn sample_report() -> ImportReport {
        let mut windows = profile(
            "Warehouse",
            ServiceKind::Mssql,
            Environment::Prod,
            "sql.internal",
            1433,
            Some("dw"),
        );
        windows.auth = AuthMethod::WindowsAuth;
        ImportReport {
            source_label: "DBeaver workspace".to_string(),
            imported: vec![
                imported(
                    profile(
                        "Analytics",
                        ServiceKind::Postgres,
                        Environment::Dev,
                        "localhost",
                        5432,
                        Some("analytics"),
                    ),
                    Some("pg-secret"),
                ),
                imported(
                    profile(
                        "EXISTING-PG",
                        ServiceKind::Postgres,
                        Environment::Test,
                        "127.0.0.1",
                        5432,
                        None,
                    ),
                    Some("duplicate-name-secret"),
                ),
                imported(windows, None),
            ],
            skipped: vec![
                SkippedConnection {
                    name: "MySQL".to_string(),
                    driver: "MySQL".to_string(),
                    reason: "Unsupported database type in Kestrel".to_string(),
                },
                SkippedConnection {
                    name: "SQLite".to_string(),
                    driver: "SQLite".to_string(),
                    reason: "Unsupported database type in Kestrel".to_string(),
                },
            ],
            credentials_warning: Some("Credentials could not be decrypted.".to_string()),
        }
    }

    #[test]
    fn duplicate_detection_matches_name_and_endpoint_identity() {
        let existing = vec![
            profile(
                "Existing PG",
                ServiceKind::Postgres,
                Environment::Dev,
                "LocalHost",
                5432,
                Some("app"),
            ),
            profile(
                "Cached",
                ServiceKind::Redis,
                Environment::Dev,
                "cache.local",
                6379,
                None,
            ),
        ];
        let mut state = DBeaverImportState::new();
        let report = ImportReport {
            source_label: "test".to_string(),
            imported: vec![
                imported(
                    profile(
                        "analytics",
                        ServiceKind::Postgres,
                        Environment::Test,
                        "other.local",
                        5432,
                        None,
                    ),
                    Some("secret"),
                ),
                imported(
                    profile(
                        "existing pg",
                        ServiceKind::Mssql,
                        Environment::Test,
                        "different.local",
                        1433,
                        None,
                    ),
                    Some("secret"),
                ),
                imported(
                    profile(
                        "Another",
                        ServiceKind::Postgres,
                        Environment::Prod,
                        "LOCALHOST",
                        5432,
                        Some("app"),
                    ),
                    None,
                ),
                imported(
                    profile(
                        "Another endpoint",
                        ServiceKind::Redis,
                        Environment::Dev,
                        "CACHE.local",
                        6379,
                        None,
                    ),
                    None,
                ),
                imported(
                    profile(
                        "Same host different db",
                        ServiceKind::Postgres,
                        Environment::Dev,
                        "localhost",
                        5432,
                        Some("other"),
                    ),
                    None,
                ),
            ],
            skipped: Vec::new(),
            credentials_warning: None,
        };

        state.set_report(report, &existing);

        assert!(!state.is_duplicate(0), "different name and endpoint is new");
        assert!(state.is_duplicate(1), "name matches case-insensitively");
        assert!(state.is_duplicate(2), "same endpoint identity matches");
        assert!(state.is_duplicate(3), "host comparison folds case");
        assert!(
            !state.is_duplicate(4),
            "same host and port with a different database is not a duplicate"
        );
        assert_eq!(
            state.selected.iter().copied().collect::<Vec<_>>(),
            vec![0, 4],
            "only non-duplicates are selected by default"
        );
    }

    #[test]
    fn selection_controls_toggle_select_all_and_build_entries() {
        let existing = vec![profile(
            "existing-pg",
            ServiceKind::Postgres,
            Environment::Test,
            "127.0.0.1",
            5432,
            None,
        )];
        let mut state = DBeaverImportState::new();
        state.set_report(sample_report(), &existing);
        assert_eq!(state.total_count(), 3);
        assert_eq!(state.selected_count(), 2);
        assert_eq!(state.selected_entries().len(), 2);
        assert!(state.is_duplicate(1));
        assert!(!state.is_selected(1));

        state.toggle(1);
        assert!(state.is_selected(1));
        assert_eq!(state.selected_count(), 3);
        let entries = state.selected_entries();
        assert_eq!(entries[0].0.name, "Analytics");
        assert_eq!(entries[0].1.as_deref(), Some("pg-secret"));
        assert_eq!(entries[1].0.name, "EXISTING-PG");
        assert_eq!(entries[2].0.name, "Warehouse");
        assert_eq!(entries[2].1, None);

        state.select_none();
        assert_eq!(state.selected_count(), 0);
        assert!(state.selected_entries().is_empty());

        state.select_all();
        assert_eq!(state.selected_count(), 3);
        state.toggle(0);
        assert!(!state.is_selected(0));
        state.toggle(99);
        assert_eq!(state.selected_count(), 2);
    }

    #[test]
    fn missing_username_entries_stay_unselected_and_cannot_be_toggled() {
        let mut blank = profile(
            "Blank Username",
            ServiceKind::Postgres,
            Environment::Dev,
            "blank.internal",
            5432,
            Some("app"),
        );
        blank.auth = AuthMethod::Credentials {
            username: "   ".to_string(),
            secret_key: SecretKey::for_profile(blank.id),
        };
        let mut redis = profile(
            "Password-only Redis",
            ServiceKind::Redis,
            Environment::Dev,
            "cache.local",
            6379,
            None,
        );
        redis.auth = AuthMethod::Credentials {
            username: String::new(),
            secret_key: SecretKey::for_profile(redis.id),
        };
        let valid = profile(
            "Analytics",
            ServiceKind::Postgres,
            Environment::Dev,
            "localhost",
            5432,
            Some("analytics"),
        );
        let report = ImportReport {
            source_label: "test".to_string(),
            imported: vec![
                imported(valid, Some("secret")),
                imported(blank, Some("secret")),
                imported(redis, Some("redis-secret")),
            ],
            skipped: Vec::new(),
            credentials_warning: None,
        };
        let mut state = DBeaverImportState::new();
        state.set_report(report, &[]);

        assert!(!state.needs_username(0));
        assert!(state.needs_username(1));
        assert!(!state.needs_username(2), "Redis may omit the username");
        assert_eq!(
            state.selected.iter().copied().collect::<Vec<_>>(),
            vec![0, 2]
        );
        state.toggle(1);
        assert!(!state.is_selected(1));
        state.select_all();
        assert!(!state.is_selected(1));
        assert_eq!(state.selected_count(), 2);
        assert_eq!(state.selected_entries().len(), 2);
    }

    #[test]
    fn auth_status_and_skipped_summary_cover_reported_values() {
        let report = sample_report();
        assert_eq!(auth_status_text(&report.imported[0]), "Password");
        assert_eq!(auth_status_text(&report.imported[2]), "Windows Auth");
        let no_password = imported(
            profile(
                "No password",
                ServiceKind::Postgres,
                Environment::Dev,
                "localhost",
                5432,
                None,
            ),
            None,
        );
        assert_eq!(auth_status_text(&no_password), "No password");
        assert_eq!(
            skipped_summary_text(&report.skipped),
            "2 skipped (unsupported in Kestrel): MySQL, SQLite"
        );
    }

    type SubmittedEntries = Rc<RefCell<Option<Vec<(ConnectionProfile, Option<String>)>>>>;

    fn render(vcx: &mut VisualTestContext) {
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
    }

    #[gpui_kit::test]
    fn dialog_renders_warning_and_skipped_rows_and_submits_selected(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });

        let existing = vec![profile(
            "existing-pg",
            ServiceKind::Postgres,
            Environment::Test,
            "127.0.0.1",
            5432,
            None,
        )];
        let submitted: SubmittedEntries = Rc::new(RefCell::new(None));
        let report = sample_report();
        let (_, vcx) =
            cx.add_window_view(move |window, cx| Root::new(cx.new(|_| EmptyRoot), window, cx));
        let submitted_cb = submitted.clone();
        vcx.update(|window, cx| {
            open_dbeaver_import_dialog_with_report(
                existing,
                report,
                move |entries, _, _| {
                    *submitted_cb.borrow_mut() = Some(entries);
                },
                window,
                cx,
            );
        });

        render(vcx);
        assert!(vcx.debug_bounds("dbeaver-import-dialog").is_some());
        assert!(vcx.debug_bounds("dbeaver-scan-local").is_some());
        assert!(vcx.debug_bounds("dbeaver-choose-file").is_some());
        assert!(vcx.debug_bounds("dbeaver-credentials-warning").is_some());
        assert!(vcx.debug_bounds("dbeaver-skipped-summary").is_some());
        assert!(vcx.debug_bounds("dbeaver-import-row-0").is_some());
        assert!(vcx.debug_bounds("dbeaver-import-row-1").is_some());
        assert!(vcx.debug_bounds("dbeaver-import-row-2").is_some());
        assert!(vcx.debug_bounds("dbeaver-import-submit").is_some());

        // The duplicate starts unchecked. Clicking its checkbox selects it before importing.
        vcx.update(|window, cx| {
            window.click(("dbeaver-import-checkbox", 1usize), cx);
        });
        render(vcx);

        vcx.update(|window, cx| {
            window.click("dbeaver-import-submit", cx);
        });
        vcx.run_until_parked();

        let entries = submitted
            .borrow()
            .clone()
            .expect("submitting invokes the import callback");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].0.name, "Analytics");
        assert_eq!(entries[0].1.as_deref(), Some("pg-secret"));
        assert_eq!(entries[1].0.name, "EXISTING-PG");
        assert_eq!(entries[1].1.as_deref(), Some("duplicate-name-secret"));
        assert_eq!(entries[2].0.name, "Warehouse");
        assert_eq!(entries[2].1, None);
        render(vcx);
        assert!(
            vcx.debug_bounds("dbeaver-import-dialog").is_none(),
            "submitting closes the DBeaver import dialog"
        );
    }

    #[gpui_kit::test]
    fn select_none_disables_submit_and_select_all_reenables_it(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let existing = Vec::new();
        let submitted: SubmittedEntries = Rc::new(RefCell::new(None));
        let report = sample_report();

        let (_, vcx) =
            cx.add_window_view(move |window, cx| Root::new(cx.new(|_| EmptyRoot), window, cx));
        let submitted_cb = submitted.clone();
        vcx.update(|window, cx| {
            open_dbeaver_import_dialog_with_report(
                existing,
                report,
                move |entries, _, _| {
                    *submitted_cb.borrow_mut() = Some(entries);
                },
                window,
                cx,
            );
        });
        render(vcx);

        vcx.update(|window, cx| {
            window.click("dbeaver-select-none", cx);
        });
        render(vcx);
        vcx.update(|window, cx| {
            window.click("dbeaver-import-submit", cx);
        });
        vcx.run_until_parked();
        assert!(
            submitted.borrow().is_none(),
            "submit is disabled while no connection is selected"
        );

        vcx.update(|window, cx| {
            window.click("dbeaver-select-all", cx);
        });
        render(vcx);
        vcx.update(|window, cx| {
            window.click("dbeaver-import-submit", cx);
        });
        vcx.run_until_parked();
        let entries = submitted
            .borrow()
            .clone()
            .expect("select all allows submitting every row");
        assert_eq!(entries.len(), 3);
    }

    struct EmptyRoot;

    impl gpui_kit::Render for EmptyRoot {
        fn render(
            &mut self,
            _window: &mut gpui_kit::Window,
            _cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            gpui_kit::div()
        }
    }
}
