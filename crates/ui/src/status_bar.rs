//! Bottom status bar: profile counts, the current selection and operation results.

use std::time::Duration;

use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::env_style;
use crate::motion::{fade_in, status_dot};
use crate::state::{AppServices, ProfilesModel};

/// How long a successful operation message stays on screen.
const SUCCESS_MESSAGE_LIFETIME: Duration = Duration::from_secs(6);

/// Read-only status strip bound to the shared profile model.
pub struct StatusBarView {
    profiles: Entity<ProfilesModel>,
    startup_warning: Option<String>,
    focus_handle: FocusHandle,
    /// One-shot timer that clears the success message it was started for.
    _clear_task: Option<Task<()>>,
    /// `status_seq` the pending clear timer was started for.
    clear_seq: Option<u64>,
    _observation: Subscription,
}

impl StatusBarView {
    /// Creates the status bar.
    pub fn new(profiles: Entity<ProfilesModel>, cx: &mut Context<Self>) -> Self {
        let startup_warning = AppServices::global(cx).startup_warning.clone();
        let observation = cx.observe(&profiles, |this, _, cx| {
            this.schedule_status_clear(cx);
            cx.notify();
        });
        Self {
            profiles,
            startup_warning,
            focus_handle: cx.focus_handle(),
            _clear_task: None,
            clear_seq: None,
            _observation: observation,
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
}

impl Focusable for StatusBarView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for StatusBarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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

        bar = bar.right(concat!("Kestrel v", env!("CARGO_PKG_VERSION")));

        v_flex().id("status-bar").w_full().child(bar)
    }
}
