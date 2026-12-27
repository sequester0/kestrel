//! Import connections from DataGrip.
//!
//! DataGrip stores connection metadata in `dataSources.xml` (with per-user fields in a sibling
//! `dataSources.local.xml`), in local JetBrains configuration directories, or as XML snippets
//! copied from the DataGrip data sources view. The view scans or pastes off the UI thread,
//! previews the imported connections, and hands the chosen profiles plus any plaintext secrets
//! to the caller for persistence.
//!
//! Selection state is shared with the DBeaver import dialog through [`DBeaverImportState`] so
//! duplicate detection, username validation and batch selection behave identically.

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
use kestrel_core::import::datagrip;
use kestrel_core::{ConnectionProfile, ImportReport, ImportedConnection};

use crate::connection_color;
use crate::dialogs::dbeaver_import_dialog::{
    DBeaverImportState, auth_status_text, skipped_summary_text,
};
use crate::env_style;
use crate::icons::{self, Lucide};
use crate::runtime;

/// Callback receiving the selected imported connections and their plaintext secrets.
pub type DataGripImportCallback =
    Rc<dyn Fn(Vec<(ConnectionProfile, Option<String>)>, &mut Window, &mut App)>;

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

/// Dialog view for scanning DataGrip, pasting XML from the clipboard, or picking a
/// `dataSources.xml` file and choosing connections to import.
pub struct DataGripImportDialogView {
    existing_profiles: Vec<ConnectionProfile>,
    state: DBeaverImportState,
    loading: bool,
    error: Option<String>,
    on_import: DataGripImportCallback,
    dialog_id: Option<DialogId>,
    focus_handle: FocusHandle,
}

impl DataGripImportDialogView {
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
        on_import: DataGripImportCallback,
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

        let task = runtime::spawn_blocking_io(cx, datagrip::import_from_local_datagrip);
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

    fn paste_from_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
        let Some(text) = clipboard.filter(|text| !text.trim().is_empty()) else {
            self.state = DBeaverImportState::default();
            self.error = Some(format!(
                "Clipboard is empty — copy data sources in DataGrip with {} first",
                crate::shortcuts::label(crate::shortcuts::COPY_CELL)
            ));
            cx.notify();
            return;
        };
        if text.len() > datagrip::MAX_XML_BYTES {
            self.state = DBeaverImportState::default();
            self.error = Some(format!(
                "Clipboard XML is {} bytes, exceeding the {} byte safety limit",
                text.len(),
                datagrip::MAX_XML_BYTES
            ));
            cx.notify();
            return;
        }
        self.loading = true;
        self.error = None;
        self.state = DBeaverImportState::default();
        cx.notify();

        let task = runtime::spawn_blocking_io(cx, move || {
            datagrip::import_from_xml_str(&text, None, "Clipboard")
        });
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
            prompt: Some(SharedString::from("Select DataGrip dataSources.xml")),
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
                    datagrip::import_from_xml_path(&path)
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
            .id("datagrip-import-source-bar")
            .debug_selector(|| "datagrip-import-source-bar".to_string())
            .w_full()
            .min_w_0()
            .items_center()
            .gap_2()
            .child(
                Button::new("datagrip-scan-local")
                    .debug_selector(|| "datagrip-scan-local".to_string())
                    .outline()
                    .small()
                    .icon(Lucide::RefreshCw)
                    .label("Scan Local DataGrip")
                    .disabled(self.loading)
                    .on_click(cx.listener(|this, _, window, cx| this.scan_local(window, cx))),
            )
            .child(
                Button::new("datagrip-paste-clipboard")
                    .debug_selector(|| "datagrip-paste-clipboard".to_string())
                    .outline()
                    .small()
                    .icon(Lucide::Copy)
                    .label("Paste from Clipboard")
                    .disabled(self.loading)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.paste_from_clipboard(window, cx)),
                    ),
            )
            .child(
                Button::new("datagrip-choose-file")
                    .debug_selector(|| "datagrip-choose-file".to_string())
                    .outline()
                    .small()
                    .icon(Lucide::Folder)
                    .label("Choose dataSources.xml…")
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
                    .id("datagrip-credentials-warning")
                    .debug_selector(|| "datagrip-credentials-warning".to_string())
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
                .id("datagrip-selection-summary")
                .debug_selector(|| "datagrip-selection-summary".to_string())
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
                    Button::new("datagrip-select-all")
                        .debug_selector(|| "datagrip-select-all".to_string())
                        .ghost()
                        .small()
                        .label("Select All")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.select_all();
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("datagrip-select-none")
                        .debug_selector(|| "datagrip-select-none".to_string())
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
            .id("datagrip-import-list")
            .debug_selector(|| "datagrip-import-list".to_string())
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
            let row_selector = format!("datagrip-import-row-{index}");
            let check_selector = format!("datagrip-import-checkbox-{index}");
            let warning_selector = format!("datagrip-import-warning-{index}");
            let color_selector = format!("datagrip-import-color-{index}");
            let mut row = h_flex()
                .id(("datagrip-import-row", index))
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
                    Checkbox::new(("datagrip-import-checkbox", index))
                        .checked(selected)
                        .disabled(missing_username)
                        .debug_selector(move || check_selector.clone())
                        .on_change(cx.listener(move |this, _, _, cx| {
                            this.state.toggle(index);
                            cx.notify();
                        })),
                )
                .child(icons::service_brand_icon(profile.kind, px(16.)))
                .when_some(profile.color, |this, color| {
                    this.child(
                        connection_color::swatch(color, theme.is_dark())
                            .id(("datagrip-import-color", index))
                            .debug_selector(move || color_selector.clone()),
                    )
                })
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
                                        "Username required — edit in DataGrip or add manually",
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
                                    .id(("datagrip-import-warning", index))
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
                    .id("datagrip-skipped-summary")
                    .debug_selector(|| "datagrip-skipped-summary".to_string())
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

impl Focusable for DataGripImportDialogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DataGripImportDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let report = self.state.report.as_ref();
        let mut body = v_flex()
            .id("datagrip-import-dialog")
            .debug_selector(|| "datagrip-import-dialog".to_string())
            .w_full()
            .min_w_0()
            .gap_3()
            .child(self.render_source_bar(report, cx));

        if self.loading {
            body = body.child(
                h_flex()
                    .id("datagrip-import-loading")
                    .debug_selector(|| "datagrip-import-loading".to_string())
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
                            .child("Scanning DataGrip data sources…"),
                    ),
            );
        } else if let Some(error) = self.error.clone() {
            body = body.child(
                h_flex()
                    .id("datagrip-import-error")
                    .debug_selector(|| "datagrip-import-error".to_string())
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
                        "Scan your local DataGrip configuration, paste data sources from your \
                         clipboard, or choose a dataSources.xml file to preview connections.",
                    ),
            );
        }

        body
    }
}

fn open_datagrip_import_dialog_inner(
    existing_profiles: Vec<ConnectionProfile>,
    initial_report: Option<ImportReport>,
    on_import: DataGripImportCallback,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    let view =
        cx.new(|cx| DataGripImportDialogView::new_with_callback(existing_profiles, on_import, cx));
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
            .title("Import from DataGrip")
            .w(px(640.))
            .child(dialog_view)
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("datagrip-import-cancel")
                            .debug_selector(|| "datagrip-import-cancel".to_string())
                            .label("Cancel")
                            .on_click(move |_, window, cx| {
                                cancel_view.update(cx, |this, cx| this.close(window, cx));
                            }),
                    )
                    .child(
                        Button::new("datagrip-import-submit")
                            .debug_selector(|| "datagrip-import-submit".to_string())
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

/// Opens the DataGrip import dialog against the current Kestrel profiles.
pub fn open_datagrip_import_dialog(
    existing_profiles: impl AsRef<[ConnectionProfile]>,
    on_import: impl Fn(Vec<(ConnectionProfile, Option<String>)>, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    open_datagrip_import_dialog_inner(
        existing_profiles.as_ref().to_vec(),
        None,
        Rc::new(on_import),
        window,
        cx,
    )
}

/// Opens the DataGrip import dialog with a preloaded report, primarily for tests.
pub fn open_datagrip_import_dialog_with_report(
    existing_profiles: impl AsRef<[ConnectionProfile]>,
    report: ImportReport,
    on_import: impl Fn(Vec<(ConnectionProfile, Option<String>)>, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    open_datagrip_import_dialog_inner(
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
    use std::time::Duration;

    use gpui_kit::component::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, ClipboardItem, TestAppContext, VisualTestContext};
    use kestrel_core::{
        AuthMethod, ConnectionColor, ConnectionProfile, Environment, ImportReport,
        ImportedConnection, SecretKey, ServiceKind, SkippedConnection,
    };
    use uuid::Uuid;

    use super::{open_datagrip_import_dialog, open_datagrip_import_dialog_with_report};
    use crate::runtime::TokioRuntime;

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

    fn imported(profile: ConnectionProfile) -> ImportedConnection {
        ImportedConnection {
            has_password: false,
            profile,
            secret: None,
            source_id: Uuid::new_v4().to_string(),
            warnings: vec!["No password was found in DataGrip; enter it manually.".to_string()],
        }
    }

    fn sample_report() -> ImportReport {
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
        let mut windows = profile(
            "Warehouse",
            ServiceKind::Mssql,
            Environment::Prod,
            "sql.internal",
            1433,
            Some("dw"),
        );
        windows.auth = AuthMethod::WindowsAuth;
        windows.color = Some(ConnectionColor::Sky);
        let mut redis = profile(
            "Cache",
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
        ImportReport {
            source_label: "dataSources.xml".to_string(),
            imported: vec![
                imported(profile(
                    "Analytics",
                    ServiceKind::Postgres,
                    Environment::Dev,
                    "localhost",
                    5432,
                    Some("analytics"),
                )),
                imported(profile(
                    "existing-pg",
                    ServiceKind::Postgres,
                    Environment::Test,
                    "127.0.0.1",
                    5432,
                    None,
                )),
                imported(windows),
                imported(blank),
                imported(redis),
            ],
            skipped: vec![SkippedConnection {
                name: "Legacy MySQL".to_string(),
                driver: "com.mysql.cj.jdbc.Driver".to_string(),
                reason: "Unsupported database type in Kestrel".to_string(),
            }],
            credentials_warning: Some("DataGrip stores passwords in the OS keychain.".to_string()),
        }
    }

    type SubmittedEntries = Rc<RefCell<Option<Vec<(ConnectionProfile, Option<String>)>>>>;

    fn render(vcx: &mut VisualTestContext) {
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
    }

    fn wait_for_draw(
        vcx: &mut VisualTestContext,
        mut ready: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        for _ in 0..600 {
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
            if ready(vcx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for the DataGrip import dialog");
    }

    #[gpui_kit::test]
    fn dialog_renders_warning_rows_skipped_summary_and_submits_selected(cx: &mut TestAppContext) {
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
            open_datagrip_import_dialog_with_report(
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
        assert!(vcx.debug_bounds("datagrip-import-dialog").is_some());
        assert!(vcx.debug_bounds("datagrip-scan-local").is_some());
        assert!(vcx.debug_bounds("datagrip-paste-clipboard").is_some());
        assert!(vcx.debug_bounds("datagrip-choose-file").is_some());
        assert!(vcx.debug_bounds("datagrip-credentials-warning").is_some());
        assert!(vcx.debug_bounds("datagrip-selection-summary").is_some());
        assert!(vcx.debug_bounds("datagrip-skipped-summary").is_some());
        for selector in [
            "datagrip-import-row-0",
            "datagrip-import-row-1",
            "datagrip-import-row-2",
            "datagrip-import-row-3",
            "datagrip-import-row-4",
        ] {
            assert!(
                vcx.debug_bounds(selector).is_some(),
                "{selector} must render"
            );
        }
        assert!(vcx.debug_bounds("datagrip-import-color-2").is_some());
        assert!(vcx.debug_bounds("datagrip-import-warning-0").is_some());
        assert!(vcx.debug_bounds("datagrip-import-submit").is_some());

        // Row 1 (duplicate) starts unchecked; clicking selects it. Row 3 needs a username and
        // stays unchecked even when clicked.
        vcx.update(|window, cx| {
            window.click(("datagrip-import-checkbox", 1usize), cx);
            window.click(("datagrip-import-checkbox", 3usize), cx);
        });
        render(vcx);

        vcx.update(|window, cx| {
            window.click("datagrip-import-submit", cx);
        });
        vcx.run_until_parked();

        let entries = submitted
            .borrow()
            .clone()
            .expect("submitting invokes the import callback");
        let names: Vec<&str> = entries
            .iter()
            .map(|(profile, _)| profile.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["Analytics", "existing-pg", "Warehouse", "Cache"],
            "the username-blocked row is not imported while Redis without a username is"
        );
        assert!(entries.iter().all(|(_, secret)| secret.is_none()));
        render(vcx);
        assert!(
            vcx.debug_bounds("datagrip-import-dialog").is_none(),
            "submitting closes the DataGrip import dialog"
        );
    }

    #[gpui_kit::test]
    fn select_none_disables_submit_and_select_all_excludes_username_blocked_rows(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let submitted: SubmittedEntries = Rc::new(RefCell::new(None));
        let report = sample_report();
        let (_, vcx) =
            cx.add_window_view(move |window, cx| Root::new(cx.new(|_| EmptyRoot), window, cx));
        let submitted_cb = submitted.clone();
        vcx.update(|window, cx| {
            open_datagrip_import_dialog_with_report(
                Vec::new(),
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
            window.click("datagrip-select-none", cx);
        });
        render(vcx);
        vcx.update(|window, cx| {
            window.click("datagrip-import-submit", cx);
        });
        vcx.run_until_parked();
        assert!(
            submitted.borrow().is_none(),
            "submit is disabled while no connection is selected"
        );

        vcx.update(|window, cx| {
            window.click("datagrip-select-all", cx);
        });
        render(vcx);
        vcx.update(|window, cx| {
            window.click("datagrip-import-submit", cx);
        });
        vcx.run_until_parked();
        let entries = submitted
            .borrow()
            .clone()
            .expect("select all allows submitting every importable row");
        assert_eq!(entries.len(), 4, "the blank-username row stays blocked");
        assert!(
            entries
                .iter()
                .all(|(profile, _)| profile.name != "Blank Username"),
            "username-blocked rows must never be submitted"
        );
    }

    #[gpui_kit::test]
    fn paste_from_clipboard_parses_xml_and_displays_connection(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
        });
        cx.executor().allow_parking();

        let submitted: SubmittedEntries = Rc::new(RefCell::new(None));
        let (_, vcx) =
            cx.add_window_view(move |window, cx| Root::new(cx.new(|_| EmptyRoot), window, cx));
        let submitted_cb = submitted.clone();
        vcx.update(|window, cx| {
            open_datagrip_import_dialog(
                Vec::new(),
                move |entries, _, _| {
                    *submitted_cb.borrow_mut() = Some(entries);
                },
                window,
                cx,
            );
        });
        render(vcx);
        assert!(vcx.debug_bounds("datagrip-paste-clipboard").is_some());

        vcx.write_to_clipboard(ClipboardItem::new_string(
            r##"<data-source source="LOCAL" name="Clipboard PG" uuid="clip-pg">
  <driver-ref>postgresql</driver-ref>
  <jdbc-driver>org.postgresql.Driver</jdbc-driver>
  <jdbc-url>jdbc:postgresql://localhost:5432/app</jdbc-url>
</data-source>"##
                .to_string(),
        ));
        vcx.update(|window, cx| {
            window.click("datagrip-paste-clipboard", cx);
        });
        wait_for_draw(vcx, |vcx| {
            vcx.debug_bounds("datagrip-import-row-0").is_some()
        });
        assert!(
            vcx.debug_bounds("datagrip-skipped-summary").is_none(),
            "the clipboard snippet only contains a supported connection"
        );
        assert!(vcx.debug_bounds("datagrip-credentials-warning").is_some());
    }

    #[gpui_kit::test]
    fn paste_with_empty_clipboard_shows_inline_error(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
        });

        let (_, vcx) =
            cx.add_window_view(move |window, cx| Root::new(cx.new(|_| EmptyRoot), window, cx));
        vcx.update(|window, cx| {
            open_datagrip_import_dialog(Vec::new(), |_, _, _| {}, window, cx);
        });
        render(vcx);

        vcx.write_to_clipboard(ClipboardItem::new_string("   ".to_string()));
        vcx.update(|window, cx| {
            window.click("datagrip-paste-clipboard", cx);
        });
        render(vcx);
        assert!(
            vcx.debug_bounds("datagrip-import-error").is_some(),
            "an empty clipboard shows a clear inline error"
        );
        assert!(vcx.debug_bounds("datagrip-import-row-0").is_none());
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
