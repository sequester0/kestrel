//! The default center panel shown when no connection is open.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::{ActiveTheme as _, IconName, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::icons::brand;
use crate::motion::fade_slide_in;
use crate::shortcuts;
use crate::workspace_view::NewConnection;

/// Keyboard shortcuts listed in the welcome panel.
fn keyboard_shortcuts() -> [(&'static str, SharedString); 7] {
    [
        (
            "New connection",
            shortcuts::label(shortcuts::NEW_CONNECTION),
        ),
        (
            "New query console",
            shortcuts::label(shortcuts::NEW_QUERY_CONSOLE),
        ),
        ("Run query", shortcuts::label(shortcuts::RUN_QUERY)),
        ("Cancel query", "Esc".into()),
        ("Expand snippet", "Tab".into()),
        ("Completions", shortcuts::label(shortcuts::SHOW_COMPLETIONS)),
        ("Toggle theme", shortcuts::label(shortcuts::TOGGLE_THEME)),
    ]
}

/// First-run hero: what Kestrel is, how to start and the shortcuts worth knowing.
pub struct WelcomePanel {
    focus_handle: FocusHandle,
}

impl WelcomePanel {
    /// Creates the welcome panel.
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
        }
    }
}

impl Focusable for WelcomePanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WelcomePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();

        let hero = h_flex()
            .gap_4()
            .items_center()
            .child(img(brand::LOGO_PATH).size(px(40.)).flex_shrink_0())
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_3xl().font_semibold().child("Kestrel"))
                    .child(
                        div()
                            .text_base()
                            .text_color(theme.muted_foreground)
                            .child("A single desktop console for the services you operate."),
                    ),
            );

        let get_started = v_flex()
            .flex_1()
            .min_w_0()
            .gap_3()
            .p_4()
            .rounded(theme.radius_lg)
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .child(div().text_sm().font_semibold().child("Get started"))
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Open a saved connection from the sidebar, or add a new one."),
            )
            .child(
                h_flex().gap_2().items_center().child(
                    Button::new("welcome-new-connection")
                        .primary()
                        .icon(IconName::Plus)
                        .label("New Connection")
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(NewConnection), cx);
                        }),
                ),
            );

        let mut shortcuts = v_flex().gap_2();
        for (label, keys) in keyboard_shortcuts() {
            shortcuts = shortcuts.child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(label),
                    )
                    .child(Kbd::label(keys)),
            );
        }

        let keyboard = v_flex()
            .flex_1()
            .min_w_0()
            .gap_3()
            .p_4()
            .rounded(theme.radius_lg)
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .child(div().text_sm().font_semibold().child("Keyboard"))
            .child(shortcuts);

        let content = v_flex().gap_6().max_w(px(720.)).child(hero).child(
            h_flex()
                .gap_4()
                .items_start()
                .child(get_started)
                .child(keyboard),
        );

        v_flex()
            .id("welcome-panel")
            .size_full()
            .overflow_y_scroll()
            .items_center()
            .justify_center()
            .p_8()
            .child(fade_slide_in("welcome-hero", content))
    }
}
