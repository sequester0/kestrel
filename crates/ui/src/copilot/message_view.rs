//! User, assistant, approval and error message rendering for the Copilot island.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::text::{MarkdownExtensions, TextView, TextViewStyle};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{ApprovalDecision, ApprovalKind};

use super::CopilotPanel;
use super::model::{CopilotTurn, PendingApproval, ToolStepState, ToolStepView};
use super::sql_card;
use super::tool_trace;
use crate::env_style;
use crate::syntax::highlight_text;

/// Removes Markdown image syntax so remote images can never be fetched or rendered.
pub fn sanitize_markdown(markdown: &str) -> String {
    let chars: Vec<char> = markdown.chars().collect();
    let mut out = String::with_capacity(markdown.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '!'
            && chars.get(i + 1) == Some(&'[')
            && let Some(close) = find_unescaped(&chars, i + 2, ']')
        {
            if chars.get(close + 1) == Some(&'(')
                && let Some(paren_close) = matching_paren(&chars, close + 1)
            {
                let alt: String = chars[i + 2..close].iter().collect();
                if !alt.trim().is_empty() {
                    out.push_str(&alt);
                }
                i = paren_close + 1;
                continue;
            }
            if chars.get(close + 1) == Some(&'[')
                && let Some(ref_close) = find_unescaped(&chars, close + 2, ']')
            {
                let alt: String = chars[i + 2..close].iter().collect();
                if !alt.trim().is_empty() {
                    out.push_str(&alt);
                }
                i = ref_close + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn find_unescaped(chars: &[char], start: usize, needle: char) -> Option<usize> {
    let mut i = start;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if chars[i] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn matching_paren(chars: &[char], open: usize) -> Option<usize> {
    if chars.get(open) != Some(&'(') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = open;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                i += 2;
                continue;
            }
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub(super) fn render_turn(
    turn_ix: usize,
    turn: &CopilotTurn,
    cx: &mut Context<CopilotPanel>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let is_dark = theme.is_dark();
    match turn {
        CopilotTurn::User { text } => {
            let bubble_bg = if is_dark {
                rgba(0x38bdf81c)
            } else {
                rgba(0x0284c714)
            };
            let bubble_border = if is_dark {
                rgba(0x38bdf83d)
            } else {
                rgba(0x0284c733)
            };
            v_flex()
                .id(format!("copilot-user-turn-{turn_ix}"))
                .debug_selector({
                    let selector = format!("copilot-user-turn-{turn_ix}");
                    move || selector.clone()
                })
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .items_end()
                .child(
                    div()
                        .max_w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .border_1()
                        .border_color(bubble_border)
                        .bg(bubble_bg)
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(text.clone()),
                )
                .into_any_element()
        }
        CopilotTurn::Assistant {
            status,
            tool_steps,
            pending_approvals,
            proposals,
            text,
            error,
        } => {
            let mut turn_el = v_flex()
                .id(format!("copilot-assistant-turn-{turn_ix}"))
                .debug_selector({
                    let selector = format!("copilot-assistant-turn-{turn_ix}");
                    move || selector.clone()
                })
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .gap_2();

            if let Some(status) = status {
                turn_el = turn_el.child(
                    h_flex()
                        .id(format!("copilot-status-{turn_ix}"))
                        .debug_selector(|| "copilot-status".to_string())
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .gap_1p5()
                        .items_center()
                        .child(
                            gpui_kit::component::spinner::Spinner::new()
                                .xsmall()
                                .color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(status.clone()),
                        ),
                );
            }

            if !tool_steps.is_empty() {
                turn_el = turn_el.child(tool_trace::render(turn_ix, tool_steps, cx));
            }

            for (approval_ix, approval) in pending_approvals.iter().enumerate() {
                turn_el = turn_el.child(render_approval(turn_ix, approval_ix, approval, cx));
            }

            if !text.trim().is_empty() {
                let sanitized = sanitize_markdown(text);
                let selector = format!("copilot-assistant-text-{turn_ix}");
                let inline_code_bg = if is_dark {
                    rgba(0x38bdf818)
                } else {
                    rgba(0x0284c712)
                };
                let inline_code_fg = if is_dark {
                    rgb(0x7dd3fc)
                } else {
                    rgb(0x0369a1)
                };
                let inline_code_style = StyleRefinement::default()
                    .bg(inline_code_bg)
                    .text_color(inline_code_fg)
                    .rounded(px(4.))
                    .px(px(4.));
                let code_block_style = if is_dark {
                    StyleRefinement::default()
                        .bg(rgb(0x11151d))
                        .border_1()
                        .border_color(rgba(0xffffff14))
                        .rounded(px(7.))
                } else {
                    StyleRefinement::default()
                        .bg(rgb(0xf6f8fb))
                        .border_1()
                        .border_color(theme.border)
                        .rounded(px(7.))
                };
                turn_el = turn_el.child(
                    div()
                        .id(selector.clone())
                        .debug_selector(move || selector.clone())
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(
                            TextView::markdown(format!("copilot-markdown-{turn_ix}"), sanitized)
                                .style(TextViewStyle::default().code_block(code_block_style))
                                .inline_code_style(inline_code_style)
                                .markdown_extensions(MarkdownExtensions::default().raw_html(false))
                                .selectable(true)
                                .w_full()
                                .min_w_0(),
                        ),
                );
                let invalid_citations = find_invalid_citations(text, tool_steps);
                if !invalid_citations.is_empty() {
                    let warning_id = format!("copilot-unverified-citations-{turn_ix}");
                    let warning_selector = warning_id.clone();
                    turn_el = turn_el.child(
                        div()
                            .id(warning_id)
                            .debug_selector(move || warning_selector.clone())
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .text_xs()
                            .text_color(theme.warning)
                            .child(format!(
                                "Unverified citations: {}",
                                invalid_citations.join(", ")
                            )),
                    );
                }
            }

            for (proposal_ix, proposal) in proposals.iter().enumerate() {
                turn_el = turn_el.child(sql_card::render(proposal, turn_ix, proposal_ix, cx));
            }

            if let Some(error) = error {
                turn_el = turn_el.child(
                    v_flex()
                        .id(format!("copilot-error-{turn_ix}"))
                        .debug_selector(|| "copilot-error".to_string())
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .gap_1()
                        .p_2()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.danger)
                        .bg(theme.danger.opacity(0.08))
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.danger)
                                .child("Request failed"),
                        )
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_xs()
                                .text_color(theme.danger)
                                .child(error.clone()),
                        ),
                );
            }

            turn_el.into_any_element()
        }
    }
}

fn render_approval(
    turn_ix: usize,
    approval_ix: usize,
    approval: &PendingApproval,
    cx: &mut Context<CopilotPanel>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let preview = &approval.preview;
    let environment = preview.environment;
    let call_id = approval.call_id.clone();
    let suffix = if approval_ix == 0 {
        String::new()
    } else {
        format!("-{approval_ix}")
    };

    let mut card = v_flex()
        .id(format!("copilot-approval-card{suffix}"))
        .debug_selector({
            let selector = format!("copilot-approval-card{suffix}");
            move || selector.clone()
        })
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap_2()
        .p_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.danger.opacity(0.6))
        .bg(theme.danger.opacity(0.06))
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .gap_2()
                .items_center()
                .child(env_style::tag(environment))
                .child(
                    div()
                        .min_w_0()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.foreground)
                        .child(preview.connection_name.clone()),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(preview.title.clone()),
                ),
        );

    if !preview.detail.trim().is_empty() {
        card = card.child(
            div()
                .w_full()
                .min_w_0()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(preview.detail.clone()),
        );
    }

    if let Some(sql) = &preview.sql {
        card = card.child(
            div()
                .id(format!("copilot-approval-sql{suffix}"))
                .debug_selector({
                    let selector = format!("copilot-approval-sql{suffix}");
                    move || selector.clone()
                })
                .w_full()
                .min_w_0()
                .max_h(px(180.))
                .overflow_y_scroll()
                .overflow_x_scroll()
                .p_2()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.35))
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .child(highlight_text(sql, "sql", &theme)),
        );
    }

    let deny_id = format!("copilot-approval-deny{suffix}");
    let deny_selector = deny_id.clone();
    let chat_id = format!("copilot-approval-allow-chat{suffix}");
    let chat_selector = chat_id.clone();
    let once_id = format!("copilot-approval-allow-once{suffix}");
    let once_selector = once_id.clone();
    let deny_call_id = call_id.clone();
    let chat_call_id = call_id.clone();
    let once_call_id = call_id;
    let allow_chat = preview.kind != ApprovalKind::QueuePeek;

    let mut actions = h_flex()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap_1p5()
        .items_center()
        .justify_end()
        .child(
            Button::new(deny_id)
                .outline()
                .xsmall()
                .label("Deny")
                .debug_selector(move || deny_selector.clone())
                .on_click(cx.listener(move |panel, _, _, cx| {
                    panel.answer_approval(turn_ix, &deny_call_id, ApprovalDecision::Deny, cx);
                })),
        );
    if allow_chat {
        actions = actions.child(
            Button::new(chat_id)
                .outline()
                .xsmall()
                .label("Allow this chat")
                .debug_selector(move || chat_selector.clone())
                .on_click(cx.listener(move |panel, _, _, cx| {
                    panel.answer_approval(
                        turn_ix,
                        &chat_call_id,
                        ApprovalDecision::ThisConversation,
                        cx,
                    );
                })),
        );
    }
    actions = actions.child(
        Button::new(once_id)
            .primary()
            .xsmall()
            .label("Allow once")
            .debug_selector(move || once_selector.clone())
            .on_click(cx.listener(move |panel, _, _, cx| {
                panel.answer_approval(turn_ix, &once_call_id, ApprovalDecision::Once, cx);
            })),
    );
    card.child(actions).into_any_element()
}

/// Returns cited `[E<n>]` markers that do not exist in the turn's finished tool evidence.
pub(crate) fn find_invalid_citations(text: &str, tool_steps: &[ToolStepView]) -> Vec<String> {
    let available = tool_steps
        .iter()
        .filter_map(|step| match &step.state {
            ToolStepState::Finished { evidence, .. } => Some(evidence.id.as_str()),
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    let bytes = text.as_bytes();
    let mut invalid: Vec<String> = Vec::new();
    let mut index = 0usize;
    while index + 3 < bytes.len() {
        if bytes[index] == b'[' && matches!(bytes[index + 1], b'E' | b'e') {
            let mut cursor = index + 2;
            let digits_start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if cursor > digits_start && cursor < bytes.len() && bytes[cursor] == b']' {
                let raw_id = &text[index + 1..cursor];
                let normalized = if let Some(rest) = raw_id.strip_prefix('e') {
                    format!("E{rest}")
                } else {
                    raw_id.to_string()
                };
                if !available.contains(normalized.as_str()) {
                    let marker = format!("[{normalized}]");
                    if !invalid.contains(&marker) {
                        invalid.push(marker);
                    }
                }
                index = cursor + 1;
                continue;
            }
        }
        index += 1;
    }
    invalid
}
