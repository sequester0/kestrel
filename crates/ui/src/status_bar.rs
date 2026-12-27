//! Bottom status bar: profile counts, the current selection and operation results.

use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::InstallMode;

use crate::env_style;
use crate::motion::{fade_in, status_dot};
use crate::state::{AppServices, ProfilesModel};
use crate::update::{UpdateModel, UpdateServices, UpdateState};

/// How long a successful operation message stays on screen.
const SUCCESS_MESSAGE_LIFETIME: Duration = Duration::from_secs(6);

/// Read-only status strip bound to the shared profile model.
pub struct StatusBarView {
    profiles: Entity<ProfilesModel>,
    update_model: Entity<UpdateModel>,
    startup_warning: Option<String>,
    focus_handle: FocusHandle,
    /// One-shot timer that clears the success message it was started for.
    _clear_task: Option<Task<()>>,
    /// `status_seq` the pending clear timer was started for.
    clear_seq: Option<u64>,
    _observation: Subscription,
    _update_observation: Subscription,
}

impl StatusBarView {
    /// Creates the status bar.
    pub fn new(
        profiles: Entity<ProfilesModel>,
        update_model: Entity<UpdateModel>,
        cx: &mut Context<Self>,
    ) -> Self {
        let startup_warning = AppServices::global(cx).startup_warning.clone();
        let observation = cx.observe(&profiles, |this, _, cx| {
            this.schedule_status_clear(cx);
            cx.notify();
        });
        let update_observation = cx.observe(&update_model, |_, _, cx| cx.notify());
        Self {
            profiles,
            update_model,
            startup_warning,
            focus_handle: cx.focus_handle(),
            _clear_task: None,
            clear_seq: None,
            _observation: observation,
            _update_observation: update_observation,
        }
    }

    fn warning_text(&self, cx: &App) -> Option<String> {
        let model = self.profiles.read(cx);
        if let Some(error) = &model.load_error {
            return Some(format!("Could not load connections: {error}"));
        }
        self.startup_warning.clone()
    }

    /// Starts the single auto-clear timer for the current success message.
    fn schedule_status_clear(&mut self, cx: &mut Context<Self>) {
        let (seq, is_error, has_status) = {
            let model = self.profiles.read(cx);
            (
                model.status_seq,
                model
                    .last_status
                    .as_ref()
                    .is_some_and(|status| status.is_error),
                model.last_status.is_some(),
            )
        };

        if !has_status || is_error {
            // Errors stay until replaced; drop any pending clear for an older message.
            self._clear_task = None;
            self.clear_seq = None;
            return;
        }

        // Unrelated model updates must not restart the six-second window.
        if self.clear_seq == Some(seq) {
            return;
        }

        self.clear_seq = Some(seq);
        self._clear_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(SUCCESS_MESSAGE_LIFETIME)
                .await;
            let _ = this.update(cx, |this, cx| {
                this.clear_seq = None;
                if this.profiles.read(cx).status_seq == seq {
                    this.profiles.update(cx, |model, cx| model.clear_status(cx));
                }
            });
        }));
    }

    fn render_version_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let has_update_services = UpdateServices::global(cx).is_some();
        let model = self.update_model.read(cx);
        let auto_checks_enabled = model.auto_checks_enabled();
        let check_disabled = matches!(
            model.state(),
            UpdateState::Checking { .. }
                | UpdateState::Downloading { .. }
                | UpdateState::Ready { .. }
                | UpdateState::Applying { .. }
                | UpdateState::AppliedPendingQuit
        );
        let check_model = self.update_model.clone();
        let toggle_model = self.update_model.clone();
        let version = env!("CARGO_PKG_VERSION");
        let release_url = format!("https://github.com/sequester0/kestrel/releases/tag/v{version}");
        Button::new("status-version-menu")
            .debug_selector(|| "status-version-menu".to_string())
            .xsmall()
            .ghost()
            .compact()
            .label(format!("Kestrel v{version}"))
            .tooltip("Version and updates")
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |mut menu, _, _| {
                menu = menu.min_w(px(210.));
                if has_update_services {
                    let check_model = check_model.clone();
                    let toggle_model = toggle_model.clone();
                    menu = menu
                        .item(
                            PopupMenuItem::new("Check for Updates")
                                .disabled(check_disabled)
                                .on_click(move |_, _, cx| {
                                    check_model.update(cx, |model, cx| model.check_now(cx));
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Check Automatically")
                                .checked(auto_checks_enabled)
                                .on_click(move |_, _, cx| {
                                    toggle_model
                                        .update(cx, |model, cx| model.toggle_auto_checks(cx));
                                }),
                        )
                        .separator();
                }
                let url = release_url.clone();
                menu.item(
                    PopupMenuItem::new("Release Notes").on_click(move |_, _, cx| {
                        cx.open_url(&url);
                    }),
                )
            })
            .into_any_element()
    }

    fn render_update_pill(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        UpdateServices::global(cx)?;
        let state = self.update_model.read(cx).state().clone();
        let model = self.update_model.clone();
        match state {
            UpdateState::Idle | UpdateState::Checking { manual: false } => None,
            UpdateState::Checking { manual: true } => Some(
                Button::new("update-pill")
                    .debug_selector(|| "update-pill".to_string())
                    .xsmall()
                    .compact()
                    .ghost()
                    .loading(true)
                    .disabled(true)
                    .label("Checking…")
                    .into_any_element(),
            ),
            UpdateState::UpToDate => Some(
                Button::new("update-pill")
                    .debug_selector(|| "update-pill".to_string())
                    .xsmall()
                    .compact()
                    .ghost()
                    .disabled(true)
                    .label("Up to date")
                    .into_any_element(),
            ),
            UpdateState::Available(update) => {
                let version = update.version.clone();
                match update.install {
                    InstallMode::BrowserOnly => {
                        let release_url = update.release_url.clone();
                        Some(
                            Button::new("update-pill")
                                .debug_selector(|| "update-pill".to_string())
                                .xsmall()
                                .compact()
                                .outline()
                                .label(format!("Get v{version}"))
                                .on_click(move |_, _, cx| cx.open_url(&release_url))
                                .into_any_element(),
                        )
                    }
                    InstallMode::RestartInPlace | InstallMode::OpenInstaller => Some(
                        Button::new("update-pill")
                            .debug_selector(|| "update-pill".to_string())
                            .xsmall()
                            .compact()
                            .outline()
                            .label(format!("Update v{version}"))
                            .on_click(move |_, _, cx| {
                                model.update(cx, |model, cx| model.start_download(cx));
                            })
                            .into_any_element(),
                    ),
                }
            }
            UpdateState::Downloading { progress, .. } => {
                let label = match progress.total.filter(|total| *total > 0) {
                    Some(total) => {
                        let percent =
                            (u128::from(progress.received) * 100 / u128::from(total)).min(100);
                        format!("{percent}%")
                    }
                    None => "Downloading…".to_string(),
                };
                Some(
                    Button::new("update-pill")
                        .debug_selector(|| "update-pill".to_string())
                        .xsmall()
                        .compact()
                        .ghost()
                        .loading(true)
                        .disabled(true)
                        .label(label)
                        .into_any_element(),
                )
            }
            UpdateState::Ready { update, .. } => {
                let label = match update.install {
                    InstallMode::OpenInstaller => "Open Installer",
                    InstallMode::RestartInPlace | InstallMode::BrowserOnly => "Restart to Update",
                };
                Some(
                    Button::new("update-pill")
                        .debug_selector(|| "update-pill".to_string())
                        .xsmall()
                        .compact()
                        .outline()
                        .label(label)
                        .on_click(move |_, _, cx| {
                            model.update(cx, |model, cx| model.request_restart(cx));
                        })
                        .into_any_element(),
                )
            }
            UpdateState::Applying { .. } => Some(
                Button::new("update-pill")
                    .debug_selector(|| "update-pill".to_string())
                    .xsmall()
                    .compact()
                    .ghost()
                    .loading(true)
                    .disabled(true)
                    .label("Updating…")
                    .into_any_element(),
            ),
            UpdateState::AppliedPendingQuit => Some(
                Button::new("update-pill")
                    .debug_selector(|| "update-pill".to_string())
                    .xsmall()
                    .compact()
                    .outline()
                    .label("Restart Kestrel to finish update")
                    .into_any_element(),
            ),
            UpdateState::Failed { message, .. } => Some(
                Button::new("update-pill")
                    .debug_selector(|| "update-pill".to_string())
                    .xsmall()
                    .compact()
                    .danger()
                    .outline()
                    .label("Update failed")
                    .tooltip(message)
                    .on_click(move |_, _, cx| {
                        model.update(cx, |model, cx| model.retry_failed(cx));
                    })
                    .into_any_element(),
            ),
        }
    }
}

impl Focusable for StatusBarView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for StatusBarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let version_menu = self.render_version_menu(cx);
        let update_pill = self.render_update_pill(cx);
        let theme = cx.theme();
        let model = self.profiles.read(cx);
        let total = model.profiles.len();
        let selected = model.selected_profile().cloned();
        let status = model.last_status.clone();
        let status_seq = model.status_seq;
        let warning = self.warning_text(cx);

        let connection_count = match total {
            0 => "No connections".to_string(),
            1 => "1 connection".to_string(),
            count => format!("{count} connections"),
        };

        let mut bar = StatusBar::new().left(connection_count);

        if let Some(profile) = selected {
            bar = bar.left(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().child(profile.name))
                    .child(env_style::tag(profile.environment))
                    .when(profile.read_only, |this| {
                        this.child(Tag::success().outline().small().child("read-only"))
                    }),
            );
        } else {
            bar = bar.left(
                div()
                    .text_color(theme.muted_foreground)
                    .child("No selection"),
            );
        }

        if let Some(message) = &status {
            let dot = if message.is_error {
                theme.danger
            } else {
                theme.success
            };
            let text = if message.is_error {
                theme.danger
            } else {
                theme.muted_foreground
            };
            bar = bar.left(fade_in(
                ("status-msg", status_seq),
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(status_dot(dot))
                    .child(
                        div()
                            .id("status-message")
                            .max_w(px(520.))
                            .min_w_0()
                            .truncate()
                            .text_color(text)
                            .child(message.text.clone()),
                    ),
            ));
        }

        if let Some(warning) = warning {
            bar = bar.right(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Tag::danger().small().child("Storage warning"))
                    .child(
                        div()
                            .id("storage-warning")
                            .max_w(px(640.))
                            .truncate()
                            .text_color(theme.danger)
                            .child(warning),
                    ),
            );
        }

        bar = bar.right(version_menu);
        if let Some(pill) = update_pill {
            bar = bar.right(pill);
        }

        v_flex().id("status-bar").w_full().child(bar)
    }
}
