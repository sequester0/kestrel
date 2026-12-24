//! Quick row preview dialog for foreign-key navigation.
//!
//! [`RowPreviewView`] renders one fetched row as a key/value list. Closing the dialog drops the
//! view, whose [`Drop`] implementation cancels any query still in flight.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::dialog::{DialogFooter, DialogId};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{CancellationToken, CellValue, TabularResult};

use crate::icons::Lucide;
use crate::panels::result_copy::cell_clipboard_text;
use crate::panels::result_table::display_cell;

/// Load state of a quick row preview.
#[derive(Debug, Clone)]
pub enum RowPreviewState {
    /// The referenced row is being fetched.
    Loading,
    /// The referenced row was loaded; the first row is shown.
    Ready(Arc<TabularResult>),
    /// The query returned no row.
    Empty,
    /// The preview query failed.
    Error(String),
}

/// Callback fired when the preview dialog's "Go to row" button is used.
type RowPreviewGoTo = Rc<dyn Fn(&mut Window, &mut App)>;

/// Dialog content showing the fields of one referenced row.
pub struct RowPreviewView {
    title: String,
    state: RowPreviewState,
    cancel: CancellationToken,
    on_go_to: RowPreviewGoTo,
    dialog_id: Option<DialogId>,
}

impl RowPreviewView {
    /// Creates a dialog view in the loading state.
    pub fn new(
        title: impl Into<String>,
        cancel: CancellationToken,
        on_go_to: RowPreviewGoTo,
        _cx: &mut Context<Self>,
    ) -> Self {
        Self {
            title: title.into(),
            state: RowPreviewState::Loading,
            cancel,
            on_go_to,
            dialog_id: None,
        }
    }

    /// Current load state.
    pub fn state(&self) -> &RowPreviewState {
        &self.state
    }

    /// Title shown above the field list.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Replaces the state and redraws the dialog.
    pub fn set_state(&mut self, state: RowPreviewState, cx: &mut Context<Self>) {
        self.state = state;
        cx.notify();
    }

    /// Shows a loaded row result.
    pub fn set_result(&mut self, result: Arc<TabularResult>, cx: &mut Context<Self>) {
        self.state = RowPreviewState::Ready(result);
        cx.notify();
    }

    /// Shows a query error.
    pub fn set_error(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.state = RowPreviewState::Error(message.into());
        cx.notify();
    }

    fn close(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.dialog_id {
            Some(id) => window.close_dialog_by_id(id, cx),
            None => window.close_dialog(cx),
        }
    }

    fn go_to_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state, RowPreviewState::Ready(_)) {
            return;
        }
        let callback = self.on_go_to.clone();
        self.close(window, cx);
        callback(window, cx);
    }

    fn copy_row_json(&self, cx: &mut Context<Self>) {
        let RowPreviewState::Ready(ref result) = self.state else {
            return;
        };
        let Some(row) = result.rows.first() else {
            return;
        };
        let mut map = serde_json::Map::with_capacity(row.len());
        for (index, value) in row.iter().enumerate() {
            let name = result
                .columns
                .get(index)
                .map(|meta| meta.name.clone())
                .unwrap_or_else(|| format!("column_{}", index + 1));
            let json_val = match value {
                CellValue::Null => serde_json::Value::Null,
                CellValue::Bool(b) => serde_json::Value::Bool(*b),
                CellValue::Int(n) => serde_json::Value::from(*n),
                CellValue::Float(f) => serde_json::Number::from_f64(*f)
                    .map(serde_json::Value::Number)
                    .unwrap_or_else(|| serde_json::Value::String(f.to_string())),
                CellValue::Text(t) | CellValue::Other(t) => {
                    serde_json::Value::String(t.to_string())
                }
                CellValue::Bytes(bytes) => {
                    serde_json::Value::String(format!("<{} bytes>", bytes.len()))
                }
            };
            map.insert(name, json_val);
        }
        if let Ok(pretty) = serde_json::to_string_pretty(&serde_json::Value::Object(map)) {
            cx.write_to_clipboard(ClipboardItem::new_string(pretty));
        }
    }

    fn render_state(
        &self,
        theme: &gpui_kit::component::Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match &self.state {
            RowPreviewState::Loading => h_flex()
                .id("row-preview-loading")
                .debug_selector(|| "row-preview-loading".to_string())
                .gap_2()
                .items_center()
                .justify_center()
                .py_6()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.2))
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child("Loading row…")
                .into_any_element(),
            RowPreviewState::Empty => div()
                .id("row-preview-empty")
                .debug_selector(|| "row-preview-empty".to_string())
                .py_6()
                .px_4()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.2))
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("No matching row was found.")
                .into_any_element(),
            RowPreviewState::Error(message) => v_flex()
                .id("row-preview-error")
                .debug_selector(|| "row-preview-error".to_string())
                .gap_1()
                .p_3()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.danger)
                .bg(theme.danger.opacity(0.08))
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .text_sm()
                        .font_semibold()
                        .text_color(theme.danger)
                        .child(
                            Icon::from(Lucide::TriangleAlert)
                                .small()
                                .text_color(theme.danger),
                        )
                        .child("Could not load row"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(message.clone()),
                )
                .into_any_element(),
            RowPreviewState::Ready(result) => {
                let Some(row) = result.rows.first() else {
                    return div()
                        .id("row-preview-empty")
                        .debug_selector(|| "row-preview-empty".to_string())
                        .py_6()
                        .px_4()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary.opacity(0.2))
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("No matching row was found.")
                        .into_any_element();
                };
                let mut rows_box = v_flex()
                    .id("row-preview-list")
                    .debug_selector(|| "row-preview-list".to_string())
                    .w_full()
                    .min_w_0()
                    .max_h(px(360.))
                    .overflow_y_scroll();
                for (index, value) in row.iter().enumerate() {
                    let column = result.columns.get(index);
                    let name = column
                        .map(|meta| meta.name.clone())
                        .unwrap_or_else(|| format!("column_{}", index + 1));
                    let type_name = column
                        .and_then(|meta| meta.type_name.clone())
                        .unwrap_or_default();
                    let is_null = value.is_null();
                    let display = display_cell(value);
                    let copy_text = cell_clipboard_text(value);
                    let selector = format!("row-preview-field-{index}");
                    let aria_label = format!("{name}: {}", display.text);
                    rows_box = rows_box.child(
                        h_flex()
                            .id(("row-preview-field", index))
                            .test_support()
                            .debug_selector(move || selector.clone())
                            .role(Role::ListItem)
                            .aria_label(aria_label)
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .border_t_1()
                            .border_color(theme.border.opacity(0.5))
                            .when(index % 2 == 1, |this| {
                                this.bg(theme.secondary.opacity(0.18))
                            })
                            .hover(|this| this.bg(theme.list_hover))
                            .child(
                                h_flex()
                                    .w(px(225.))
                                    .flex_shrink_0()
                                    .min_w_0()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .px_3()
                                    .py_1p5()
                                    .border_r_1()
                                    .border_color(theme.border.opacity(0.5))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_xs()
                                            .font_medium()
                                            .text_color(theme.foreground)
                                            .child(name),
                                    )
                                    .when(!type_name.is_empty(), |this| {
                                        this.child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded(theme.radius)
                                                .bg(theme.secondary.opacity(0.55))
                                                .font_family(theme.mono_font_family.clone())
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(type_name),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .px_3()
                                    .py_1p5()
                                    .child(if is_null {
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(theme.radius)
                                            .bg(theme.secondary.opacity(0.45))
                                            .italic()
                                            .font_family(theme.mono_font_family.clone())
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("NULL")
                                            .into_any_element()
                                    } else {
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .text_xs()
                                            .font_family(theme.mono_font_family.clone())
                                            .text_color(theme.foreground)
                                            .child(display.text)
                                            .into_any_element()
                                    })
                                    .when(!is_null, |this| {
                                        this.child(
                                            Button::new(("row-preview-copy", index))
                                                .ghost()
                                                .xsmall()
                                                .compact()
                                                .icon(Icon::from(Lucide::Copy))
                                                .tooltip("Copy value")
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            copy_text.clone(),
                                                        ),
                                                    );
                                                })),
                                        )
                                    }),
                            ),
                    );
                }

                v_flex()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .bg(theme.secondary.opacity(0.45))
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.muted_foreground)
                            .child(
                                div()
                                    .w(px(225.))
                                    .flex_shrink_0()
                                    .px_3()
                                    .py_1p5()
                                    .border_r_1()
                                    .border_color(theme.border.opacity(0.5))
                                    .child("Column"),
                            )
                            .child(div().flex_1().min_w_0().px_3().py_1p5().child("Value")),
                    )
                    .child(rows_box)
                    .into_any_element()
            }
        }
    }
}

impl Drop for RowPreviewView {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Render for RowPreviewView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let column_count = match &self.state {
            RowPreviewState::Ready(result) if !result.rows.is_empty() => Some(result.columns.len()),
            _ => None,
        };
        let can_go_to = column_count.is_some();
        let state = self.render_state(&theme, cx);
        let title = self.title.clone();

        v_flex()
            .id("row-preview-dialog")
            .test_support()
            .debug_selector(|| "row-preview-dialog".to_string())
            .w_full()
            .min_w_0()
            .gap_3()
            .child(
                h_flex()
                    .id("row-preview-title")
                    .debug_selector(|| "row-preview-title".to_string())
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(Icon::from(Lucide::Table).small().text_color(theme.primary))
                            .child(
                                div()
                                    .truncate()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(theme.foreground)
                                    .child(title),
                            )
                            .when_some(column_count, |this, count| {
                                this.child(
                                    div()
                                        .flex_shrink_0()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(theme.radius)
                                        .border_1()
                                        .border_color(theme.border)
                                        .bg(theme.secondary.opacity(0.4))
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(format!(
                                            "{count} column{}",
                                            if count == 1 { "" } else { "s" }
                                        )),
                                )
                            }),
                    )
                    .when(can_go_to, |this| {
                        this.child(
                            Button::new("row-preview-copy-json")
                                .ghost()
                                .xsmall()
                                .icon(Icon::from(Lucide::Copy))
                                .label("Copy JSON")
                                .tooltip("Copy row as JSON")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.copy_row_json(cx);
                                })),
                        )
                    }),
            )
            .child(state)
            .child(
                DialogFooter::new()
                    .child(
                        Button::new("row-preview-close")
                            .debug_selector(|| "row-preview-close".to_string())
                            .label("Close")
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(
                        Button::new("row-preview-go-to")
                            .debug_selector(|| "row-preview-go-to".to_string())
                            .primary()
                            .label("Go to row")
                            .disabled(!can_go_to)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.go_to_row(window, cx);
                            })),
                    ),
            )
    }
}

/// Opens a [`RowPreviewView`] dialog and returns its entity so the caller can update its state.
pub fn open_row_preview_dialog(
    title: String,
    cancel: CancellationToken,
    on_go_to: impl Fn(&mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Entity<RowPreviewView> {
    let on_go_to: RowPreviewGoTo = Rc::new(on_go_to);
    let view = cx.new(|cx| RowPreviewView::new(title, cancel, on_go_to, cx));
    let dialog_view = view.clone();
    let dialog_id = window.open_dialog(cx, move |dialog, _window, _cx| {
        dialog
            .title("Row Preview")
            .w(px(560.))
            .child(dialog_view.clone())
    });
    view.update(cx, |this, _| this.dialog_id = Some(dialog_id));
    view
}
