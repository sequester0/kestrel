//! SQL proposal card with verification state and safe actions.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::tag::{Tag, TagVariant};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{SqlProposal, SqlVerification};

use super::CopilotPanel;
use super::model::CopilotEvent;
use crate::dialogs::dml_preview_dialog;
use crate::syntax::highlight_text;

/// Renders one proposed SQL statement. `turn_ix` and `proposal_ix` keep element ids unique.
pub(super) fn render(
    proposal: &SqlProposal,
    turn_ix: usize,
    proposal_ix: usize,
    cx: &mut Context<CopilotPanel>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let language = dml_preview_dialog::highlight_language(proposal.dialect);
    let connection = proposal.connection;
    let database = proposal.database.clone();
    let run_database = database.clone();
    let sql = proposal.sql.clone();
    let insert_sql = sql.clone();
    let run_sql = sql.clone();
    let copy_sql = sql.clone();

    let target_database = proposal
        .database
        .clone()
        .unwrap_or_else(|| "default".to_string());

    let verified = matches!(proposal.verification, SqlVerification::Verified);
    let badge_selector = if verified {
        format!("copilot-sql-verified-{turn_ix}-{proposal_ix}")
    } else {
        format!("copilot-sql-unverified-{turn_ix}-{proposal_ix}")
    };
    let badge = if verified {
        Tag::new()
            .with_variant(TagVariant::Success)
            .small()
            .child("Verified")
    } else {
        Tag::new()
            .with_variant(TagVariant::Warning)
            .small()
            .child("Unverified")
    };

    let mut card = v_flex()
        .id(format!("copilot-sql-card-{turn_ix}-{proposal_ix}"))
        .debug_selector({
            let selector = format!("copilot-sql-card-{turn_ix}-{proposal_ix}");
            move || selector.clone()
        })
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap_2()
        .p_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.25));

    let mut header = h_flex()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .flex_wrap()
        .gap_2()
        .items_center()
        .child(
            div()
                .debug_selector(move || badge_selector.clone())
                .child(badge),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(format!("Database: {target_database}")),
        );

    header = header
        .child(
            Button::new(format!("copilot-sql-copy-{turn_ix}-{proposal_ix}"))
                .outline()
                .xsmall()
                .label("Copy")
                .tooltip("Copy SQL to clipboard")
                .debug_selector({
                    let selector = format!("copilot-sql-copy-{turn_ix}-{proposal_ix}");
                    move || selector.clone()
                })
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_sql.clone()));
                })),
        )
        .child(
            Button::new(format!("copilot-sql-insert-{turn_ix}-{proposal_ix}"))
                .outline()
                .xsmall()
                .label("Insert")
                .tooltip("Insert into the target SQL editor")
                .debug_selector({
                    let selector = format!("copilot-sql-insert-{turn_ix}-{proposal_ix}");
                    move || selector.clone()
                })
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(CopilotEvent::InsertSql {
                        connection,
                        database: database.clone(),
                        sql: insert_sql.clone(),
                    });
                })),
        )
        .child(
            Button::new(format!("copilot-sql-run-{turn_ix}-{proposal_ix}"))
                .primary()
                .xsmall()
                .label("Run")
                .tooltip("Run through the SQL console guardrails")
                .debug_selector({
                    let selector = format!("copilot-sql-run-{turn_ix}-{proposal_ix}");
                    move || selector.clone()
                })
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(CopilotEvent::RunSql {
                        connection,
                        database: run_database.clone(),
                        sql: run_sql.clone(),
                    });
                })),
        );
    card = card.child(header);

    if let SqlVerification::Unverified(reason) = &proposal.verification {
        card = card.child(
            div()
                .w_full()
                .min_w_0()
                .text_xs()
                .text_color(theme.warning)
                .child(reason.clone()),
        );
    }

    if !proposal.explanation.trim().is_empty() {
        card = card.child(
            div()
                .w_full()
                .min_w_0()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(proposal.explanation.clone()),
        );
    }

    card = card.child(
        div()
            .id(format!("copilot-sql-code-{turn_ix}-{proposal_ix}"))
            .debug_selector({
                let selector = format!("copilot-sql-code-{turn_ix}-{proposal_ix}");
                move || selector.clone()
            })
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .max_h(px(220.))
            .overflow_y_scroll()
            .overflow_x_scroll()
            .p_2()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background.opacity(0.6))
            .font_family(theme.mono_font_family.clone())
            .text_xs()
            .child(highlight_text(&sql, language, &theme)),
    );

    card.into_any_element()
}
