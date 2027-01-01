//! DataGrip-style DML Preview dialog.
//!
//! Shows the parameterized `UPDATE` statements a pending edit batch would execute, with a
//! production read-write confirmation checkbox. Submitting invokes the caller's callback and
//! closes the dialog.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogFooter, DialogId};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, StyledExt as _, WindowExt as _, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{Dialect, Environment};

use crate::env_style;
use crate::syntax::highlight_text;

/// Syntax-highlight language used by the preview code block for `dialect`.
pub fn highlight_language(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::TSql => "tsql",
        Dialect::Postgres | Dialect::MySql | Dialect::ClickHouse => "sql",
    }
}

/// Human-readable edit summary, e.g. `"2 changes across 1 row"`.
pub fn summary_text(edit_count: usize, row_count: usize) -> String {
    let changes = if edit_count == 1 {
        "1 change".to_string()
    } else {
        format!("{edit_count} changes")
    };
    let rows = if row_count == 1 {
        "1 row".to_string()
    } else {
        format!("{row_count} rows")
    };
    format!("{changes} across {rows}")
}

type SubmitCallback = Rc<dyn Fn(&mut Window, &mut App)>;

/// Dialog view rendering the SQL preview and production confirmation guardrail.
pub struct DmlPreviewDialogView {
    sql: String,
    dialect: Dialect,
    edit_count: usize,
    row_count: usize,
    require_prod_confirmation: bool,
    confirmed: bool,
    on_submit: SubmitCallback,
    dialog_id: Option<DialogId>,
}

impl DmlPreviewDialogView {
    /// Builds the dialog content.
    pub fn new(
        sql: String,
        dialect: Dialect,
        edit_count: usize,
        row_count: usize,
        require_prod_confirmation: bool,
        on_submit: SubmitCallback,
        _cx: &mut Context<Self>,
    ) -> Self {
        Self {
            sql,
            dialect,
            edit_count,
            row_count,
            require_prod_confirmation,
            confirmed: false,
            on_submit,
            dialog_id: None,
        }
    }

    fn close(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.dialog_id {
            Some(id) => window.close_dialog_by_id(id, cx),
            None => window.close_dialog(cx),
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let callback = self.on_submit.clone();
        callback(window, cx);
        self.close(window, cx);
    }
}

impl Render for DmlPreviewDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let language = highlight_language(self.dialect);
        let summary = summary_text(self.edit_count, self.row_count);
        let can_submit = !self.require_prod_confirmation || self.confirmed;

        v_flex()
            .id("dml-preview-dialog")
            .debug_selector(|| "dml-preview-dialog".to_string())
            .w_full()
            .min_w_0()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Executed with bound parameters in one transaction"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(summary),
                    ),
            )
            .child(
                div()
                    .id("dml-preview-sql")
                    .debug_selector(|| "dml-preview-sql".to_string())
                    .w_full()
                    .min_w_0()
                    .max_h(px(340.))
                    .overflow_y_scroll()
                    .overflow_x_scroll()
                    .p_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.35))
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .child(highlight_text(&self.sql, language, &theme)),
            )
            .when(self.require_prod_confirmation, |this| {
                this.child(
                    v_flex()
                        .gap_1()
                        .p_3()
                        .rounded(theme.radius)
                        .bg(theme.danger.opacity(0.08))
                        .border_1()
                        .border_color(theme.danger)
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.danger)
                                .child("Writes are enabled on a production connection."),
                        )
                        .child(
                            Checkbox::new("dml-preview-prod-confirm")
                                .checked(self.confirmed)
                                .label(
                                    env_style::write_confirmation_label(Environment::Prod)
                                        .unwrap_or("I understand writes affect production"),
                                )
                                .on_change(cx.listener(|this, checked, _, cx| {
                                    this.confirmed = *checked;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                DialogFooter::new()
                    .child(
                        Button::new("dml-preview-cancel")
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(
                        Button::new("dml-preview-submit")
                            .success()
                            .label("Submit")
                            .disabled(!can_submit)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

/// Opens the DML Preview dialog for a validated edit batch.
#[allow(clippy::too_many_arguments)]
pub fn open_dml_preview_dialog(
    sql: String,
    dialect: Dialect,
    edit_count: usize,
    row_count: usize,
    require_prod_confirmation: bool,
    on_submit: impl Fn(&mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    let on_submit: SubmitCallback = Rc::new(on_submit);
    let view = cx.new(|cx| {
        DmlPreviewDialogView::new(
            sql,
            dialect,
            edit_count,
            row_count,
            require_prod_confirmation,
            on_submit,
            cx,
        )
    });
    let dialog_view = view.clone();
    let dialog_id = window.open_dialog(cx, move |dialog, _window, _cx| {
        dialog
            .title("DML Preview")
            .w(px(720.))
            .child(dialog_view.clone())
    });
    view.update(cx, |this, _| this.dialog_id = Some(dialog_id));
    dialog_id
}

#[cfg(test)]
mod tests {
    use kestrel_core::Dialect;

    use super::{highlight_language, summary_text};

    #[test]
    fn summary_uses_singular_and_plural_labels() {
        assert_eq!(summary_text(1, 1), "1 change across 1 row");
        assert_eq!(summary_text(2, 1), "2 changes across 1 row");
        assert_eq!(summary_text(3, 2), "3 changes across 2 rows");
    }

    #[test]
    fn highlight_language_matches_the_provider_dialect() {
        assert_eq!(highlight_language(Dialect::TSql), "tsql");
        assert_eq!(highlight_language(Dialect::Postgres), "sql");
    }
}
