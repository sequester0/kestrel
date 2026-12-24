//! A dock tab describing one saved connection.

use gpui_kit::component::dock::{BasePanel, Panel as DockPanel, PanelEvent, TitleStyle};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{ConnectionProfile, Environment};
use uuid::Uuid;

use crate::connection_color;
use crate::env_style;
use crate::icons::service_brand_icon;
use crate::session::SavedTab;

/// Events raised by [`ConnectionPanel`] so the workspace can forget a closed tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionPanelEvent {
    /// The panel left the dock; its tab can be dropped from the workspace map.
    Closed(Uuid),
}

/// Read-only summary of a connection profile.
pub struct ConnectionPanel {
    profile: ConnectionProfile,
    missing: bool,
    focus_handle: FocusHandle,
}

impl ConnectionPanel {
    /// Creates a panel for `profile`.
    pub fn new(profile: ConnectionProfile, cx: &mut Context<Self>) -> Self {
        Self {
            profile,
            missing: false,
            focus_handle: cx.focus_handle(),
        }
    }

    /// Replaces the snapshot shown by the panel after an edit.
    pub fn set_profile(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        self.profile = profile;
        self.missing = false;
        cx.notify();
    }

    /// Marks the panel as pointing at a profile that no longer exists.
    pub fn mark_missing(&mut self, cx: &mut Context<Self>) {
        self.missing = true;
        cx.notify();
    }

    /// The profile currently displayed.
    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    /// Persisted session description of this summary tab.
    pub fn saved_tab(&self, _cx: &App) -> SavedTab {
        SavedTab::Summary {
            connection_id: self.profile.id,
        }
    }

    fn is_prod(&self) -> bool {
        self.profile.environment == Environment::Prod
    }

    fn metadata_row(
        label: &'static str,
        value: impl Into<SharedString>,
        cx: &App,
    ) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .justify_between()
            .items_center()
            .gap_4()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(label),
            )
            .child(div().text_sm().child(value.into()))
    }
}

impl Focusable for ConnectionPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for ConnectionPanel {}
impl EventEmitter<ConnectionPanelEvent> for ConnectionPanel {}

impl BasePanel for ConnectionPanel {
    fn panel_name(&self) -> &'static str {
        "Connection"
    }

    fn closable(&self, _: &App) -> bool {
        true
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(ConnectionPanelEvent::Closed(self.profile.id));
    }
}

impl DockPanel for ConnectionPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(SharedString::from(self.profile.name.clone()))
    }

    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .gap_2()
            .items_center()
            .child(service_brand_icon(self.profile.kind, px(16.)))
            .when(self.is_prod(), |this| {
                this.child(
                    div()
                        .size(px(8.))
                        .rounded_full()
                        .bg(theme.danger)
                        .flex_shrink_0(),
                )
            })
            .when_some(self.profile.color, |this, color| {
                this.child(connection_color::swatch(color, theme.is_dark()))
            })
            .child(self.profile.name.clone())
    }

    fn title_style(&self, cx: &App) -> Option<TitleStyle> {
        let theme = cx.theme();
        self.is_prod().then_some(TitleStyle {
            background: theme.danger,
            foreground: theme.danger_foreground,
        })
    }
}

impl Render for ConnectionPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let prod = self.is_prod();
        let accent = env_style::accent_color(self.profile.environment, cx);
        let read_only = self.profile.read_only;
        let kind = self.profile.kind;
        let host = if self.profile.host.trim().is_empty() {
            "Use kubeconfig".to_string()
        } else {
            self.profile.host.clone()
        };
        let port = self
            .profile
            .port
            .map(|port| port.to_string())
            .unwrap_or_else(|| "—".to_string());
        let database = self
            .profile
            .database
            .clone()
            .filter(|database| !database.trim().is_empty())
            .unwrap_or_else(|| "—".to_string());
        let auth = self.profile.auth.kind().label();
        let banner = env_style::read_only_banner(self.profile.environment, read_only);
        let warning = env_style::environment_warning(self.profile.environment, read_only);

        v_flex()
            .id("connection-panel")
            .size_full()
            .overflow_y_scroll()
            .when(prod, |this| this.border_t_4().border_color(accent))
            .when_some(
                connection_color::accent_bar(self.profile.color, theme.is_dark()),
                |this, bar| this.child(bar),
            )
            .child(
                v_flex()
                    .p_6()
                    .gap_4()
                    .max_w(px(780.))
                    .w_full()
                    .when(prod, |this| {
                        this.child(
                            v_flex()
                                .gap_1()
                                .px_4()
                                .py_3()
                                .rounded(theme.radius)
                                .bg(accent.opacity(0.12))
                                .border_1()
                                .border_color(accent)
                                .child(
                                    div()
                                        .text_sm()
                                        .font_semibold()
                                        .text_color(accent)
                                        .child(banner.unwrap_or("PRODUCTION")),
                                )
                                .when_some(warning, |this, warning| {
                                    this.child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(warning),
                                    )
                                }),
                        )
                    })
                    .when(self.missing, |this| {
                        this.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded(theme.radius)
                                .bg(theme.danger.opacity(0.12))
                                .text_sm()
                                .text_color(theme.danger)
                                .child("This connection profile was deleted."),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(service_brand_icon(kind, px(22.)))
                            .child(
                                div()
                                    .text_2xl()
                                    .font_semibold()
                                    .child(self.profile.name.clone()),
                            )
                            .child(env_style::tag(self.profile.environment))
                            .child(Tag::secondary().small().child(kind.label().to_string()))
                            .when(read_only, |this| {
                                this.child(Tag::success().outline().small().child("Read-only"))
                            }),
                    )
                    .child(
                        v_flex()
                            .child(Self::metadata_row("Service", kind.label().to_string(), cx))
                            .child(Self::metadata_row(
                                "Environment",
                                env_style::display_name(self.profile.environment),
                                cx,
                            ))
                            .child(Self::metadata_row("Host", host, cx))
                            .child(Self::metadata_row("Port", port, cx))
                            .child(Self::metadata_row("Database", database, cx))
                            .child(Self::metadata_row("Authentication", auth.to_string(), cx))
                            .child(Self::metadata_row(
                                "Access",
                                if read_only {
                                    "Read-only"
                                } else {
                                    "Writes allowed"
                                },
                                cx,
                            )),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        "Provider-specific views (queries, logs, keys and objects) arrive \
                                 in a later phase.",
                    )),
            )
    }
}
