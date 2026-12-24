//! Compact scope header for the Copilot island.

use std::collections::BTreeSet;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, Theme, h_flex,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{AgentFocus, ConnectionProfile, Environment};
use uuid::Uuid;

use super::CopilotPanel;
use crate::env_style;
use crate::icons::{Lucide, service_brand_icon};

/// Extracts the host (including an optional port) from an endpoint URL for display.
///
/// Credentials and paths are dropped so the header only shows where requests go.
pub fn endpoint_host(endpoint_url: &str) -> String {
    let trimmed = endpoint_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    if host.trim().is_empty() {
        trimmed.to_string()
    } else {
        host.trim().to_string()
    }
}

/// Compact emerald pill that keeps Copilot's read-only guarantee visible in the header.
fn read_only_pill(theme: &Theme) -> AnyElement {
    let is_dark = theme.is_dark();
    let bg = if is_dark {
        rgba(0x10b9811f)
    } else {
        rgba(0x10b98118)
    };
    let border = if is_dark {
        rgba(0x10b9814d)
    } else {
        rgba(0x05966940)
    };
    let fg = if is_dark {
        rgb(0x34d399)
    } else {
        rgb(0x059669)
    };
    h_flex()
        .id("copilot-read-only")
        .test_support()
        .debug_selector(|| "copilot-read-only".to_string())
        .flex_shrink_0()
        .items_center()
        .gap(px(4.))
        .h(px(20.))
        .px(px(7.))
        .rounded(px(6.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .font_family(theme.mono_font_family.clone())
        .text_size(px(10.))
        .font_semibold()
        .text_color(fg)
        .child(Icon::from(Lucide::Lock).size(px(10.)).text_color(fg))
        .child("READ-ONLY")
        .into_any_element()
}

/// Vibrant semantic environment badge used in the Copilot scope header.
fn environment_badge(environment: Environment, theme: &Theme) -> AnyElement {
    let is_dark = theme.is_dark();
    let (bg, border, fg): (Hsla, Hsla, Hsla) = match environment {
        Environment::Prod => {
            let fg = if is_dark {
                rgb(0xfca5a5)
            } else {
                rgb(0xdc2626)
            };
            (rgba(0xef444428).into(), rgba(0xef444466).into(), fg.into())
        }
        Environment::Test => {
            let fg = if is_dark {
                rgb(0xfbbf24)
            } else {
                rgb(0xb45309)
            };
            (rgba(0xf59e0b24).into(), rgba(0xf59e0b55).into(), fg.into())
        }
        Environment::Dev => {
            let fg = if is_dark {
                rgb(0x34d399)
            } else {
                rgb(0x047857)
            };
            (rgba(0x10b98124).into(), rgba(0x10b98155).into(), fg.into())
        }
    };
    h_flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .h(px(18.))
        .px(px(6.))
        .rounded(px(4.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .font_family(theme.mono_font_family.clone())
        .text_size(px(9.))
        .font_semibold()
        .line_height(relative(1.))
        .text_color(fg)
        .child(env_style::tag_label(environment))
        .into_any_element()
}

fn render_trigger(
    panel: &CopilotPanel,
    selected_count: usize,
    trigger_profile: Option<&ConnectionProfile>,
    cx: &mut Context<CopilotPanel>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let mut content = h_flex().min_w_0().gap_1().items_center();
    if let Some(profile) = trigger_profile {
        content = content
            .child(service_brand_icon(profile.kind, px(13.)))
            .child(
                div()
                    .min_w_0()
                    .max_w(px(120.))
                    .truncate()
                    .whitespace_nowrap()
                    .text_xs()
                    .text_color(theme.foreground)
                    .child(profile.name.clone()),
            );
        if selected_count > 1 {
            content = content.child(
                div()
                    .flex_shrink_0()
                    .px_1()
                    .rounded(theme.radius)
                    .bg(theme.secondary.opacity(0.75))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("+{}", selected_count - 1)),
            );
        }
    } else {
        content = content.child(
            div()
                .flex_shrink_0()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("0 sources"),
        );
    }
    let chevron = if panel.scope_picker_open {
        Lucide::ChevronUp
    } else {
        Lucide::ChevronDown
    };
    content = content.child(
        Icon::from(chevron)
            .xsmall()
            .text_color(theme.muted_foreground),
    );

    Button::new("copilot-scope-picker-toggle")
        .outline()
        .xsmall()
        .compact()
        .tooltip("Choose which sources Copilot can query")
        .debug_selector(|| "copilot-scope-picker-toggle".to_string())
        .on_click(cx.listener(|panel, _, _, cx| panel.toggle_scope_picker(cx)))
        .child(content)
        .into_any_element()
}

fn render_picker(
    panel: &CopilotPanel,
    environment: Environment,
    profiles: &[ConnectionProfile],
    selected: &BTreeSet<Uuid>,
    cx: &mut Context<CopilotPanel>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let active_connection = panel.active_connection;

    let mut list = v_flex()
        .id("copilot-scope-list")
        .debug_selector(|| "copilot-scope-list".to_string())
        .w_full()
        .min_w_0()
        .gap_1()
        .max_h(px(220.))
        .overflow_y_scroll();

    for profile in profiles {
        let id = profile.id;
        let is_selected = selected.contains(&id);
        let is_active = active_connection == Some(id);
        let row_selector = format!("copilot-scope-chip-{id}");
        let row_id = row_selector.clone();

        let mut check = div()
            .size(px(13.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(3.))
            .border_1()
            .text_xs()
            .font_semibold()
            .text_color(theme.primary);
        check = if is_selected {
            check
                .border_color(theme.primary)
                .bg(theme.primary.opacity(0.12))
                .child("✓")
        } else {
            check.border_color(theme.border)
        };

        let mut row = h_flex()
            .id(row_id)
            .test_support()
            .debug_selector(move || row_selector.clone())
            .w_full()
            .min_w_0()
            .gap_2()
            .items_center()
            .px_1p5()
            .py_1()
            .rounded(theme.radius)
            .cursor_pointer()
            .hover(|this| this.bg(theme.list_hover))
            .when(is_selected, |this| this.bg(theme.primary.opacity(0.08)))
            .on_click(cx.listener(move |panel, _, _, cx| {
                panel.toggle_source(id, cx);
            }))
            .child(check)
            .child(service_brand_icon(profile.kind, px(14.)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .whitespace_nowrap()
                    .text_xs()
                    .text_color(theme.foreground)
                    .child(profile.name.clone()),
            );
        if is_active {
            row = row.child(
                div()
                    .flex_shrink_0()
                    .px_1()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.primary.opacity(0.4))
                    .text_xs()
                    .text_color(theme.primary)
                    .child("active"),
            );
        }
        row = row.child(
            div()
                .flex_shrink_0()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(profile.kind.label()),
        );
        list = list.child(row);
    }

    v_flex()
        .id("copilot-scope-picker")
        .test_support()
        .debug_selector(|| "copilot-scope-picker".to_string())
        .w_full()
        .min_w_0()
        .gap_1()
        .p_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.popover)
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .gap_1()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.muted_foreground)
                        .child(format!("Sources in {}", env_style::tag_label(environment))),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_1()
                        .items_center()
                        .child(
                            Button::new("copilot-scope-select-all")
                                .ghost()
                                .xsmall()
                                .compact()
                                .label("All")
                                .tooltip("Select every source in this environment")
                                .debug_selector(|| "copilot-scope-select-all".to_string())
                                .on_click(cx.listener(|panel, _, _, cx| {
                                    panel.select_all_sources(cx);
                                })),
                        )
                        .child(
                            Button::new("copilot-scope-active-only")
                                .ghost()
                                .xsmall()
                                .compact()
                                .label("Active only")
                                .tooltip("Select only the active connection")
                                .debug_selector(|| "copilot-scope-active-only".to_string())
                                .on_click(cx.listener(|panel, _, _, cx| {
                                    panel.select_active_source_only(cx);
                                })),
                        ),
                ),
        )
        .child(list)
        .into_any_element()
}

/// Renders the scope header: environment, source picker, endpoint host and island actions.
pub(super) fn render(panel: &CopilotPanel, cx: &mut Context<CopilotPanel>) -> AnyElement {
    let theme = cx.theme().clone();
    let environment = panel.environment;
    let active_connection = panel.active_connection;
    let profiles: Vec<ConnectionProfile> = {
        let model = panel.profiles.read(cx);
        match environment {
            Some(environment) => model
                .profiles
                .iter()
                .filter(|profile| profile.environment == environment)
                .cloned()
                .collect(),
            None => Vec::new(),
        }
    };
    let selected: BTreeSet<Uuid> = panel.selected_connections.clone();
    let selected_count = profiles
        .iter()
        .filter(|profile| selected.contains(&profile.id))
        .count();
    let trigger_profile = active_connection
        .and_then(|id| {
            profiles
                .iter()
                .find(|profile| profile.id == id && selected.contains(&profile.id))
        })
        .or_else(|| {
            profiles
                .iter()
                .find(|profile| selected.contains(&profile.id))
        });
    let configured = panel.ai.is_configured();
    let host = endpoint_host(&panel.ai.config().endpoint_url);
    let focus_pill = match panel.focus.as_ref() {
        Some(AgentFocus::Document {
            database,
            collection,
            ..
        }) => {
            let database = database
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let collection = collection
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            Some(match (database, collection) {
                (Some(database), Some(collection)) => {
                    format!("MongoDB · {database} › {collection}")
                }
                (Some(database), None) => format!("MongoDB · {database}"),
                (None, Some(collection)) => format!("MongoDB · {collection}"),
                (None, None) => "MongoDB".to_string(),
            })
        }
        _ => None,
    };

    let mut env_row = h_flex().gap_2().items_center().min_w_0();
    if let Some(environment) = environment {
        env_row = env_row
            .child(environment_badge(environment, &theme))
            .child(render_trigger(panel, selected_count, trigger_profile, cx));
    } else {
        env_row = env_row
            .child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .child("NO SCOPE"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Open a connection tab"),
            );
    }

    let endpoint = if configured && !host.is_empty() {
        format!("Sends to {host}")
    } else if configured {
        "AI endpoint not set".to_string()
    } else {
        "AI not configured".to_string()
    };

    let scope_bar = v_flex()
        .id("copilot-scope-bar")
        .debug_selector(|| "copilot-scope-bar".to_string())
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .gap_2()
        .px_3()
        .py_2()
        .border_b_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .min_w_0()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .size(px(20.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(6.))
                                .border_1()
                                .border_color(theme.info.opacity(0.25))
                                .bg(theme.info.opacity(0.12))
                                .child(
                                    Icon::from(Lucide::Sparkles).xsmall().text_color(theme.info),
                                ),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .font_semibold()
                                .text_color(theme.foreground)
                                .child("Kestrel Copilot"),
                        ),
                )
                .child(read_only_pill(&theme)),
        )
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .gap_2()
                .items_center()
                .justify_between()
                .child(env_row)
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            Button::new("copilot-new-chat")
                                .ghost()
                                .xsmall()
                                .label("New chat")
                                .tooltip("Start a new conversation")
                                .debug_selector(|| "copilot-new-chat".to_string())
                                .on_click(cx.listener(|panel, _, window, cx| {
                                    panel.new_chat(window, cx);
                                })),
                        )
                        .child(
                            Button::new("copilot-history-toggle")
                                .ghost()
                                .xsmall()
                                .compact()
                                .icon(Lucide::Clock)
                                .selected(panel.history_open)
                                .accessibility_label("Conversation history")
                                .tooltip("Conversation history")
                                .debug_selector(|| "copilot-history-toggle".to_string())
                                .on_click(cx.listener(|panel, _, _, cx| {
                                    panel.toggle_history(cx);
                                })),
                        )
                        .child(
                            Button::new("copilot-ai-settings")
                                .ghost()
                                .xsmall()
                                .compact()
                                .icon(IconName::Settings)
                                .accessibility_label("AI settings")
                                .tooltip("AI settings")
                                .debug_selector(|| "copilot-ai-settings".to_string())
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(super::CopilotEvent::OpenAiSettings);
                                })),
                        )
                        .child(
                            Button::new("copilot-close")
                                .ghost()
                                .xsmall()
                                .compact()
                                .label("×")
                                .accessibility_label("Close Copilot")
                                .tooltip("Close Copilot")
                                .debug_selector(|| "copilot-close".to_string())
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(super::CopilotEvent::CloseRequested);
                                })),
                        ),
                ),
        )
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .gap_1p5()
                .items_center()
                .child(
                    Icon::from(Lucide::Sparkles)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(endpoint),
                )
                .when_some(focus_pill, |this, label| {
                    this.child(
                        h_flex()
                            .id("copilot-context-pill")
                            .test_support()
                            .debug_selector(|| "copilot-context-pill".to_string())
                            .flex_shrink_0()
                            .gap_1()
                            .items_center()
                            .px_1p5()
                            .py_0p5()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.secondary.opacity(0.45))
                            .child(
                                Icon::from(Lucide::Database)
                                    .xsmall()
                                    .text_color(theme.muted_foreground),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(label),
                            ),
                    )
                }),
        );

    if panel.scope_picker_open
        && let Some(environment) = environment
    {
        scope_bar
            .child(render_picker(panel, environment, &profiles, &selected, cx))
            .into_any_element()
    } else {
        scope_bar.into_any_element()
    }
}
