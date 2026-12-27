//! Table delegate that renders one materialized SQL result set.
//!
//! The delegate owns only presentation state: the result itself is shared through an [`Arc`] so
//! the export path and the table never copy the rows. Formatting decisions (NULL and byte labels,
//! single-line previews) live in pure helpers so they can be unit-tested without a window.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::table::{Column, TableDelegate, TableSelection, TableState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{CellValue, EditValue, Editability, TableRef, TabularResult};

use crate::icons::Lucide;
use crate::panels::result_copy::{cell_clipboard_text, row_clipboard_tsv};
use crate::panels::result_edit::EditBuffer;
use crate::shortcuts;

/// One column pair of a foreign key relationship.
#[derive(Debug, Clone)]
pub struct FkPair {
    /// Result data-column index of the referencing column, or `None` when it is not projected.
    pub data_col: Option<usize>,
    /// Referenced column name on the target table.
    pub ref_col: String,
    /// SQL type used to format T-SQL literal values for the referenced column.
    pub sql_type: String,
}

/// Foreign key relationship attached to a result column for badges and cell navigation.
#[derive(Debug, Clone)]
pub struct FkLink {
    /// Constraint name.
    pub name: String,
    /// Referenced table.
    pub ref_table: TableRef,
    /// Referencing/referenced column pairs.
    pub pairs: Vec<FkPair>,
}

/// Action available for a foreign-key cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FkAction {
    /// Navigate the result view to the referenced row.
    GoTo,
    /// Open the quick row preview dialog for the referenced row.
    Preview,
}

/// Callback invoked when a foreign-key cell action is triggered.
pub type FkHandler = Rc<dyn Fn(FkAction, usize, usize, &mut Window, &mut App)>;

fn table_display_name(table: &TableRef) -> String {
    match table.schema.as_deref().map(str::trim) {
        Some(schema) if !schema.is_empty() => format!("{schema}.{}", table.name),
        _ => table.name.clone(),
    }
}

gpui_kit::actions!(
    kestrel_result_grid,
    [
        CopyCell,
        CopyRow,
        StartCellEdit,
        CancelCellEdit,
        SetCellNull
    ]
);

/// Active inline cell editor state owned by the result table delegate.
struct ActiveEditor {
    row: usize,
    col: usize,
    seed: String,
    input: Entity<InputState>,
    _sub: Subscription,
}

/// Maximum number of characters kept from a cell before it is ellipsized.
pub const MAX_PREVIEW_CHARS: usize = 200;

/// Number of leading rows sampled when a result first sizes its columns.
const INITIAL_SAMPLE_ROWS: usize = 200;
/// Maximum width a data column springs to when a result first loads.
const INITIAL_COLUMN_MAX_WIDTH: Pixels = px(360.);
/// Minimum width a data column can be dragged or fitted down to.
const DATA_COLUMN_MIN_WIDTH: Pixels = px(60.);
/// Maximum width a data column can be dragged or fitted up to.
const DATA_COLUMN_MAX_WIDTH: Pixels = px(900.);
/// Minimum width of the leading row-number column.
const ROW_NUMBER_MIN_WIDTH: Pixels = px(40.);
/// Horizontal cell padding the table applies at its default (`Medium`) size.
const TABLE_CELL_HORIZONTAL_PADDING: Pixels = px(16.);
/// Average advance width of a body or header name character.
const BODY_CHAR_WIDTH: f32 = 7.8;
/// Average advance width of a `text_xs` type label character.
const TYPE_CHAR_WIDTH: f32 = 6.4;
/// Gap between a column's name and its type label.
const HEADER_GAP: Pixels = px(8.);
/// Cell padding plus slack so a header's name and type never clip.
const HEADER_PADDING: Pixels = px(40.);
/// Cell padding plus slack around a cell's text.
const CELL_PADDING: Pixels = px(28.);

/// The display form of one cell, independent of any window or theme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellDisplay {
    /// Text to draw (and to read to assistive technology).
    pub text: String,
    /// Whether the value is a number that should be right-aligned.
    pub numeric: bool,
}

/// Collapses `text` onto its first line and ellipsizes it at [`MAX_PREVIEW_CHARS`].
///
/// Excel-style cells often contain multi-line text; the table shows a single line and exports
/// keep the full value, so the preview never carries a newline.
pub fn truncate_preview(text: &str) -> String {
    let first_line = text.lines().next().unwrap_or("");
    let mut preview: String = first_line.chars().take(MAX_PREVIEW_CHARS).collect();
    if preview.chars().count() < first_line.chars().count() {
        preview.push('…');
    }
    preview
}

/// Formats one value the way the result table draws it.
pub fn display_cell(value: &CellValue) -> CellDisplay {
    match value {
        CellValue::Null => CellDisplay {
            text: "NULL".to_string(),
            numeric: false,
        },
        CellValue::Bytes(bytes) => CellDisplay {
            text: format!("<{} bytes>", bytes.len()),
            numeric: false,
        },
        CellValue::Int(_) | CellValue::Float(_) => CellDisplay {
            text: value.to_string(),
            numeric: true,
        },
        CellValue::Bool(_) | CellValue::Text(_) | CellValue::Other(_) => CellDisplay {
            text: truncate_preview(&value.to_string()),
            numeric: false,
        },
    }
}

/// Width that comfortably holds the largest row number for `row_count` rows.
fn row_number_width(row_count: usize) -> Pixels {
    let digits = row_count.max(1).to_string().len();
    px(24. + digits as f32 * 8.)
        .ceil()
        .max(ROW_NUMBER_MIN_WIDTH)
}

/// Estimates how wide `data_col` must be to show its header and sampled cell values without
/// truncation.
///
/// `sample_limit` inspects only the first that many rows when set; [`None`] inspects every loaded
/// row. The estimate includes cell padding and is clamped to
/// [`DATA_COLUMN_MIN_WIDTH`]..=`max_width`.
fn measure_column_width(
    result: &TabularResult,
    data_col: usize,
    sample_limit: Option<usize>,
    max_width: Pixels,
) -> Pixels {
    measure_column_width_with_edits(result, None, data_col, sample_limit, max_width)
}

fn measure_column_width_with_edits(
    result: &TabularResult,
    edits: Option<&EditBuffer>,
    data_col: usize,
    sample_limit: Option<usize>,
    max_width: Pixels,
) -> Pixels {
    let Some(meta) = result.columns.get(data_col) else {
        return DATA_COLUMN_MIN_WIDTH;
    };

    let name_chars = meta.name.chars().count();
    let type_chars = meta
        .type_name
        .as_deref()
        .map_or(0, |type_name| type_name.chars().count());
    let mut header_px = name_chars as f32 * BODY_CHAR_WIDTH + HEADER_PADDING.as_f32();
    if type_chars > 0 {
        header_px += HEADER_GAP.as_f32() + type_chars as f32 * TYPE_CHAR_WIDTH;
    }

    let rows = match sample_limit {
        Some(limit) => &result.rows[..result.rows.len().min(limit)],
        None => result.rows.as_slice(),
    };
    let widest_chars = rows
        .iter()
        .enumerate()
        .filter_map(|(row_ix, row)| {
            let original = row.get(data_col)?;
            let pending = edits.and_then(|buffer| buffer.get(row_ix, data_col));
            let value = EditBuffer::effective_cell_value(original, pending);
            Some(display_cell(&value).text.chars().count())
        })
        .max()
        .unwrap_or(0);
    let content_px = widest_chars as f32 * BODY_CHAR_WIDTH + CELL_PADDING.as_f32();

    let upper = max_width.max(DATA_COLUMN_MIN_WIDTH);
    px(header_px.max(content_px))
        .ceil()
        .max(DATA_COLUMN_MIN_WIDTH)
        .min(upper)
}

/// Builds the table columns for `result`: a fixed row-number column followed by one column per
/// result-set column, each sized from its header and a sample of its cells.
fn build_columns(result: &TabularResult) -> Vec<Column> {
    let mut columns = Vec::with_capacity(result.columns.len() + 1);
    let row_width = row_number_width(result.row_count());
    columns.push(
        Column::new("row-number", "#")
            .width(row_width)
            .min_width(row_width)
            .max_width(row_width)
            .fixed_left()
            .resizable(false)
            .movable(false)
            .selectable(false)
            .text_right(),
    );

    for (index, meta) in result.columns.iter().enumerate() {
        let width = measure_column_width(
            result,
            index,
            Some(INITIAL_SAMPLE_ROWS),
            INITIAL_COLUMN_MAX_WIDTH,
        );
        columns.push(
            Column::new(
                SharedString::from(format!("col-{index}")),
                meta.name.clone(),
            )
            .width(width)
            .min_width(DATA_COLUMN_MIN_WIDTH)
            .max_width(DATA_COLUMN_MAX_WIDTH),
        );
    }

    columns
}

/// [`TableDelegate`] over a [`TabularResult`].
pub struct ResultTableDelegate {
    result: Arc<TabularResult>,
    columns: Vec<Column>,
    edits: EditBuffer,
    active_editor: Option<ActiveEditor>,
    read_only: bool,
    submitting: bool,
    query_running: bool,
    fk_links: Vec<FkLink>,
    fk_handler: Option<FkHandler>,
}

impl ResultTableDelegate {
    /// Creates a delegate for `result`.
    pub fn new(result: Arc<TabularResult>) -> Self {
        let columns = build_columns(&result);
        Self {
            result,
            columns,
            edits: EditBuffer::default(),
            active_editor: None,
            read_only: false,
            submitting: false,
            query_running: false,
            fk_links: Vec::new(),
            fk_handler: None,
        }
    }

    /// Replaces the rendered result and rebuilds the columns.
    ///
    /// Callers must refresh the surrounding [`TableState`](gpui_kit::component::table::TableState)
    /// afterwards so it re-reads the new column layout.
    pub fn set_result(&mut self, result: Arc<TabularResult>) {
        self.columns = build_columns(&result);
        self.result = result;
        self.active_editor = None;
        self.edits.revert_all();
        self.submitting = false;
        self.query_running = false;
        self.fk_links.clear();
        self.fk_handler = None;
    }

    /// Foreign-key links currently attached to this result.
    pub fn fk_links(&self) -> &[FkLink] {
        &self.fk_links
    }

    /// Replaces the foreign-key links and action handler without rebuilding column widths.
    pub fn set_fk_links(&mut self, links: Vec<FkLink>, handler: Option<FkHandler>) {
        self.fk_links = links;
        self.fk_handler = handler;
    }

    /// Links that reference `data_col`.
    fn links_for_col(&self, data_col: usize) -> impl Iterator<Item = (usize, &FkLink)> {
        self.fk_links.iter().enumerate().filter(move |(_, link)| {
            link.pairs
                .iter()
                .any(|pair| pair.data_col == Some(data_col))
        })
    }

    /// Validates that every projected key column of `link` has a usable effective value in
    /// `row_ix`, including pending edits.
    fn fk_link_precheck(&self, row_ix: usize, link: &FkLink) -> Result<(), String> {
        for pair in &link.pairs {
            let Some(data_col) = pair.data_col else {
                return Err("key column is missing from the result".to_string());
            };
            let Some(original) = self.original_cell_value(row_ix, data_col) else {
                return Err("row is no longer available".to_string());
            };
            let value =
                EditBuffer::effective_cell_value(original, self.edits.get(row_ix, data_col));
            match value {
                CellValue::Null => return Err("key value is NULL".to_string()),
                CellValue::Bytes(_) => return Err("binary keys are not supported".to_string()),
                CellValue::Float(value) if !value.is_finite() => {
                    return Err("key value is not finite".to_string());
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The result currently displayed.
    pub fn result(&self) -> &TabularResult {
        &self.result
    }

    /// Original value at a data cell, where `data_col` zero is the first result column.
    pub fn original_cell_value(&self, row_ix: usize, data_col: usize) -> Option<&CellValue> {
        self.result
            .rows
            .get(row_ix)
            .and_then(|row| row.get(data_col))
    }

    /// Effective value at a data cell, applying any pending edit.
    pub fn cell_value(&self, row_ix: usize, data_col: usize) -> Option<CellValue> {
        let original = self.original_cell_value(row_ix, data_col)?;
        Some(EditBuffer::effective_cell_value(
            original,
            self.edits.get(row_ix, data_col),
        ))
    }

    /// Effective value at a grid cell, where column zero is the `#` row-number column and every
    /// other column is a data column offset by one.
    pub fn grid_cell(&self, row_ix: usize, col_ix: usize) -> Option<CellValue> {
        col_ix
            .checked_sub(1)
            .and_then(|data_col| self.cell_value(row_ix, data_col))
    }

    /// Full clipboard text for grid cell `(row_ix, col_ix)`.
    ///
    /// Returns `None` for the `#` column or an out-of-range cell.
    pub fn clipboard_cell_text(&self, row_ix: usize, col_ix: usize) -> Option<String> {
        self.grid_cell(row_ix, col_ix)
            .as_ref()
            .map(cell_clipboard_text)
    }

    /// Clipboard TSV text for the entire row at `row_ix`, using pending values when present.
    pub fn clipboard_row_text(&self, row_ix: usize) -> Option<String> {
        let row = self.result.rows.get(row_ix)?;
        let values: Vec<CellValue> = row
            .iter()
            .enumerate()
            .map(|(data_col, original)| {
                EditBuffer::effective_cell_value(original, self.edits.get(row_ix, data_col))
            })
            .collect();
        Some(row_clipboard_tsv(&values))
    }

    /// Pending edits snapshot.
    pub fn edits(&self) -> &EditBuffer {
        &self.edits
    }

    /// Whether `row_ix` has a pending edit.
    pub fn is_row_dirty(&self, row_ix: usize) -> bool {
        self.edits.is_row_dirty(row_ix)
    }

    /// Whether an inline editor is currently open.
    pub fn has_active_editor(&self) -> bool {
        self.active_editor.is_some()
    }

    /// Cell `(row_ix, data_col)` currently open in the inline editor.
    pub fn active_editor_cell(&self) -> Option<(usize, usize)> {
        self.active_editor
            .as_ref()
            .map(|editor| (editor.row, editor.col))
    }

    /// Whether edits are blocked by an in-flight submit.
    pub fn submitting(&self) -> bool {
        self.submitting
    }

    /// Updates the read-only guard. A read-only switch closes any open inline editor.
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
        if read_only {
            self.active_editor = None;
        }
    }

    /// Updates the submitting guard.
    pub fn set_submitting(&mut self, submitting: bool) {
        self.submitting = submitting;
    }

    /// Updates the running-query guard.
    pub fn set_query_running(&mut self, running: bool) {
        self.query_running = running;
    }

    /// Drops any inline editor and discards every pending edit.
    pub fn reset_editing_state(&mut self) {
        self.active_editor = None;
        self.edits.revert_all();
    }

    /// Cancels editing after a connection/profile change and marks the result non-editable.
    pub fn invalidate_editing(&mut self, reason: &str) {
        self.active_editor = None;
        self.edits.revert_all();
        let result = Arc::make_mut(&mut self.result);
        result.editability = Editability::Unavailable(reason.to_string());
    }

    /// Discards every pending edit while keeping an open editor (if any) untouched.
    pub fn revert_edits(&mut self) {
        self.edits.revert_all();
    }

    /// Replaces the original result cells with read-back values.
    pub fn apply_readback(&mut self, values: &[(usize, usize, CellValue)]) {
        let result = Arc::make_mut(&mut self.result);
        for (row_ix, data_col, value) in values {
            if let Some(cell) = result
                .rows
                .get_mut(*row_ix)
                .and_then(|row| row.get_mut(*data_col))
            {
                *cell = value.clone();
            }
        }
    }

    /// Validates an inline edit and returns the editor seed text.
    fn edit_precheck(&self, row: usize, data_col: usize) -> Result<String, String> {
        if self.read_only {
            return Err("Connection is read-only".to_string());
        }
        if self.submitting {
            return Err("Submitting changes…".to_string());
        }
        if self.query_running {
            return Err("Wait for the running query to finish".to_string());
        }
        let Editability::Editable(target) = &self.result.editability else {
            return Err(match &self.result.editability {
                Editability::Unavailable(reason) => reason.clone(),
                _ => "Inline editing is not available for this result".to_string(),
            });
        };
        let Some(column) = target.columns.get(data_col).and_then(Option::as_ref) else {
            return Err("This column cannot be edited".to_string());
        };
        if let Err(reason) = &column.editable {
            return Err(reason.clone());
        }
        let Some(original) = self.original_cell_value(row, data_col) else {
            return Err("Cell is out of range".to_string());
        };
        let value = EditBuffer::effective_cell_value(original, self.edits.get(row, data_col));
        let seed = if value.is_null() {
            String::new()
        } else {
            value.to_string()
        };
        if seed.contains('\n') || seed.contains('\r') {
            return Err("Multi-line values cannot be edited inline".to_string());
        }
        Ok(seed)
    }

    /// Checks whether the cell at `(row, data_col)` may be set to `NULL`.
    fn set_null_precheck(&self, row: usize, data_col: usize) -> Result<CellValue, String> {
        if self.read_only {
            return Err("Connection is read-only".to_string());
        }
        if self.submitting {
            return Err("Submitting changes…".to_string());
        }
        if self.query_running {
            return Err("Wait for the running query to finish".to_string());
        }
        let Editability::Editable(target) = &self.result.editability else {
            return Err(match &self.result.editability {
                Editability::Unavailable(reason) => reason.clone(),
                _ => "Inline editing is not available for this result".to_string(),
            });
        };
        let Some(column) = target.columns.get(data_col).and_then(Option::as_ref) else {
            return Err("This column cannot be edited".to_string());
        };
        if let Err(reason) = &column.editable {
            return Err(reason.clone());
        }
        if !column.nullable {
            return Err(format!("Column {} is not nullable", column.name));
        }
        self.original_cell_value(row, data_col)
            .cloned()
            .ok_or_else(|| "Cell is out of range".to_string())
    }

    /// Whether the cell at `(row, data_col)` can be set to `NULL`.
    fn can_set_null(&self, row: usize, data_col: usize) -> bool {
        self.set_null_precheck(row, data_col).is_ok()
    }
}

impl TableDelegate for ResultTableDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.result.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        self.columns.get(col_ix).cloned().unwrap_or_default()
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if col_ix == 0 {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child("#")
                .into_any_element();
        }

        let Some(meta) = self.result.columns.get(col_ix - 1) else {
            return div().into_any_element();
        };
        let data_col = col_ix - 1;
        let fk_targets: Vec<String> = self
            .links_for_col(data_col)
            .map(|(_, link)| {
                let columns = link
                    .pairs
                    .iter()
                    .map(|pair| pair.ref_col.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("FK → {}({columns})", table_display_name(&link.ref_table))
            })
            .collect();
        let fk_tooltip = fk_targets.join("\n");
        let theme = cx.theme();

        h_flex()
            .w_full()
            .min_w_0()
            .gap_1p5()
            .items_center()
            .when(!fk_targets.is_empty(), |this| {
                this.child(
                    div()
                        .id(("result-fk-badge", data_col))
                        .debug_selector(move || format!("result-fk-badge-{data_col}"))
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .tooltip(move |window, cx| {
                            Tooltip::new(fk_tooltip.clone()).build(window, cx)
                        })
                        .child(
                            Icon::from(Lucide::KeyRound)
                                .xsmall()
                                .text_color(theme.primary),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .whitespace_nowrap()
                    .font_medium()
                    .child(SharedString::from(meta.name.clone())),
            )
            .when_some(meta.type_name.clone(), |this, type_name| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(type_name)),
                )
            })
            .into_any_element()
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();

        if col_ix == 0 {
            let dirty = self.edits.is_row_dirty(row_ix);
            let color = if dirty {
                theme.primary
            } else {
                theme.muted_foreground
            };
            return div()
                .id(("result-row-select", row_ix))
                .test_support()
                .size_full()
                .flex()
                .items_center()
                .justify_end()
                .gap_1()
                .when(dirty, |this| this.bg(theme.primary.opacity(0.10)))
                .font_family(theme.mono_font_family.clone())
                .text_color(color)
                .when(dirty, |this| {
                    this.child(
                        div()
                            .size(px(5.))
                            .rounded_full()
                            .flex_shrink_0()
                            .bg(theme.primary),
                    )
                })
                .child((row_ix + 1).to_string())
                .on_click(cx.listener(move |table, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    table.set_selected_row(row_ix, cx);
                }))
                .into_any_element();
        }

        let Some(data_col) = col_ix.checked_sub(1) else {
            return div().into_any_element();
        };
        let Some(original) = self.original_cell_value(row_ix, data_col) else {
            return div().into_any_element();
        };
        let pending = self.edits.get(row_ix, data_col);
        let dirty = pending.is_some();
        let value = EditBuffer::effective_cell_value(original, pending);
        let display = display_cell(&value);

        let active_input = self
            .active_editor
            .as_ref()
            .filter(|editor| editor.row == row_ix && editor.col == data_col)
            .map(|editor| editor.input.clone());
        if let Some(input) = active_input {
            return div()
                .id((
                    "result-cell-editor",
                    ((row_ix as u64) << 32) | data_col as u64,
                ))
                .key_context("ResultCellEditor")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .px(px(6.))
                .py(px(2.))
                .bg(theme.primary.opacity(0.08))
                .border_l_2()
                .border_color(theme.primary.opacity(0.8))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .on_action(cx.listener(
                    |table: &mut TableState<ResultTableDelegate>,
                     _: &CancelCellEdit,
                     window,
                     cx| {
                        cancel_active_editor_in_table(table, window, cx);
                    },
                ))
                .child(Input::new(&input).small().w_full().min_w_0())
                .into_any_element();
        }

        let cell = match &value {
            CellValue::Null => div()
                .w_full()
                .truncate()
                .whitespace_nowrap()
                .italic()
                .text_color(theme.muted_foreground)
                .child("NULL")
                .into_any_element(),
            CellValue::Bytes(_) => div()
                .w_full()
                .truncate()
                .whitespace_nowrap()
                .text_color(theme.muted_foreground)
                .child(display.text)
                .into_any_element(),
            _ if display.numeric => div()
                .w_full()
                .truncate()
                .whitespace_nowrap()
                .text_right()
                .font_family(theme.mono_font_family.clone())
                .child(display.text)
                .into_any_element(),
            _ => div()
                .w_full()
                .truncate()
                .whitespace_nowrap()
                .child(display.text)
                .into_any_element(),
        };

        let cell_content: AnyElement = if dirty {
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .px(px(8.))
                .py(px(4.))
                .bg(theme.primary.opacity(0.18))
                .border_l_2()
                .border_color(theme.primary.opacity(0.65))
                .child(cell)
                .into_any_element()
        } else {
            cell
        };

        let link_indices: Vec<usize> = self
            .fk_links
            .iter()
            .enumerate()
            .filter(|(_, link)| {
                link.pairs
                    .iter()
                    .any(|pair| pair.data_col == Some(data_col))
            })
            .map(|(index, _)| index)
            .collect();
        if link_indices.is_empty() {
            return cell_content;
        }

        let entries: Vec<(usize, String, Option<String>)> = link_indices
            .into_iter()
            .map(|link_ix| {
                let link = &self.fk_links[link_ix];
                let target = table_display_name(&link.ref_table);
                let reason = self.fk_link_precheck(row_ix, link).err();
                (link_ix, target, reason)
            })
            .collect();
        let handler = self.fk_handler.clone();
        let table_entity = cx.entity().downgrade();
        let grid_col = col_ix;

        div()
            .id(("result-fk-cell", ((row_ix as u64) << 32) | data_col as u64))
            .size_full()
            .relative()
            .context_menu(move |mut menu, _window, cx| {
                if let Some(table) = table_entity.upgrade() {
                    table.update(cx, |table, cx| {
                        table.set_selected_cell(row_ix, grid_col, cx);
                    });
                }
                for (index, (link_ix, target, reason)) in entries.iter().enumerate() {
                    if index > 0 {
                        menu = menu.item(PopupMenuItem::separator());
                    }
                    let link_ix = *link_ix;
                    let go_label = match reason {
                        Some(reason) => format!("Go to {target} — {reason}"),
                        None => format!("Go to {target}"),
                    };
                    let go_handler = handler.clone();
                    menu = menu.item(
                        PopupMenuItem::new(go_label)
                            .disabled(reason.is_some())
                            .on_click(move |_, window, cx| {
                                if let Some(handler) = &go_handler {
                                    handler(FkAction::GoTo, row_ix, link_ix, window, cx);
                                }
                            }),
                    );
                    let preview_key = shortcuts::label(shortcuts::PREVIEW_ROW);
                    let preview_label = match reason {
                        Some(reason) => format!("Quick preview ({preview_key}) — {reason}"),
                        None => format!("Quick preview ({preview_key})"),
                    };
                    let preview_handler = handler.clone();
                    menu = menu.item(
                        PopupMenuItem::new(preview_label)
                            .disabled(reason.is_some())
                            .on_click(move |_, window, cx| {
                                if let Some(handler) = &preview_handler {
                                    handler(FkAction::Preview, row_ix, link_ix, window, cx);
                                }
                            }),
                    );
                }
                menu
            })
            .child(cell_content)
            .into_any_element()
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        if col_ix == 0 {
            return Some(SharedString::from((row_ix + 1).to_string()));
        }
        self.grid_cell(row_ix, col_ix)
            .map(|value| SharedString::from(display_cell(&value).text))
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        if col_ix == 0 {
            return (row_ix + 1).to_string();
        }
        self.grid_cell(row_ix, col_ix)
            .map(|value| display_cell(&value).text)
            .unwrap_or_default()
    }

    fn fit_column(
        &mut self,
        col_ix: usize,
        _window: &mut Window,
        _cx: &mut Context<TableState<Self>>,
    ) -> Option<Pixels> {
        if col_ix == 0 {
            return None;
        }
        let width = measure_column_width_with_edits(
            &self.result,
            Some(&self.edits),
            col_ix - 1,
            None,
            DATA_COLUMN_MAX_WIDTH,
        );
        if let Some(column) = self.columns.get_mut(col_ix) {
            column.width = width;
        }
        // `TableState::fit_col` adds the cell padding on both sides of the content width.
        Some((width - TABLE_CELL_HORIZONTAL_PADDING).max(px(0.)))
    }
}

fn commit_active_editor_in_table(
    table: &mut TableState<ResultTableDelegate>,
    restore_focus: bool,
    window: &mut Window,
    cx: &mut Context<TableState<ResultTableDelegate>>,
) {
    let Some(editor) = table.delegate_mut().active_editor.take() else {
        return;
    };
    if table.delegate().submitting {
        return;
    }
    let row = editor.row;
    let col = editor.col;
    let text = editor.input.read(cx).value().to_string();
    if text != editor.seed {
        let original = table.delegate().original_cell_value(row, col).cloned();
        if let Some(original) = original {
            table
                .delegate_mut()
                .edits
                .set(row, col, &original, EditValue::Text(Arc::from(text)));
        }
    }
    drop(editor);
    if restore_focus {
        table.set_selected_cell(row, col + 1, cx);
        window.focus(&table.focus_handle(cx), cx);
    }
    cx.notify();
}

fn cancel_active_editor_in_table(
    table: &mut TableState<ResultTableDelegate>,
    window: &mut Window,
    cx: &mut Context<TableState<ResultTableDelegate>>,
) {
    let Some(editor) = table.delegate_mut().active_editor.take() else {
        return;
    };
    let row = editor.row;
    let col = editor.col;
    drop(editor);
    table.set_selected_cell(row, col + 1, cx);
    window.focus(&table.focus_handle(cx), cx);
    cx.notify();
}

/// Entity wrapper for the result grid that owns selection and clipboard helpers.
#[derive(Clone)]
pub struct ResultTable {
    state: Entity<TableState<ResultTableDelegate>>,
}

impl ResultTable {
    /// Creates a cell-selectable result table with row selection enabled through a custom `#`
    /// column instead of the component's built-in row header.
    pub fn new(result: Arc<TabularResult>, window: &mut Window, cx: &mut App) -> Self {
        let state = cx.new(|cx| {
            TableState::new(ResultTableDelegate::new(result), window, cx)
                .cell_selectable(true)
                .row_header(false)
                .row_selectable(true)
                .col_selectable(false)
                .col_movable(false)
        });
        Self { state }
    }

    /// The underlying table entity for rendering.
    pub fn state(&self) -> &Entity<TableState<ResultTableDelegate>> {
        &self.state
    }

    /// Replaces the displayed result and clears any selection from the previous result.
    pub fn set_result(&self, result: Arc<TabularResult>, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            table.delegate_mut().set_result(result);
            table.refresh(cx);
            table.clear_selection(cx);
        });
    }

    /// Attaches foreign-key links and the action handler without resetting column widths.
    pub fn set_fk_links(&self, links: Vec<FkLink>, handler: Option<FkHandler>, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            table.delegate_mut().set_fk_links(links, handler);
            cx.notify();
        });
    }

    /// Removes all foreign-key links from the displayed result.
    pub fn clear_fk_links(&self, cx: &mut App) {
        self.set_fk_links(Vec::new(), None, cx);
    }

    /// Foreign-key links currently attached to the displayed result.
    pub fn fk_links(&self, cx: &App) -> Vec<FkLink> {
        self.state.read(cx).delegate().fk_links().to_vec()
    }

    /// Moves keyboard focus to the grid.
    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus_handle(cx), cx);
    }

    /// Syncs the read-only guard into the delegate.
    pub fn set_read_only(&self, read_only: bool, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            table.delegate_mut().set_read_only(read_only);
            cx.notify();
        });
    }

    /// Syncs the submitting guard into the delegate.
    pub fn set_submitting(&self, submitting: bool, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            table.delegate_mut().set_submitting(submitting);
            cx.notify();
        });
    }

    /// Syncs the running-query guard into the delegate.
    pub fn set_query_running(&self, running: bool, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            table.delegate_mut().set_query_running(running);
            cx.notify();
        });
    }

    /// Whether a submit is currently in flight.
    pub fn is_submitting(&self, cx: &App) -> bool {
        self.state.read(cx).delegate().submitting()
    }

    /// Whether an inline editor is open.
    pub fn has_active_editor(&self, cx: &App) -> bool {
        self.state.read(cx).delegate().has_active_editor()
    }

    /// Cell `(row_ix, data_col)` currently open in the inline editor.
    pub fn active_editor_cell(&self, cx: &App) -> Option<(usize, usize)> {
        self.state.read(cx).delegate().active_editor_cell()
    }

    /// Pending edits snapshot.
    pub fn edits(&self, cx: &App) -> EditBuffer {
        self.state.read(cx).delegate().edits().clone()
    }

    /// Number of pending cell edits.
    pub fn pending_edit_count(&self, cx: &App) -> usize {
        self.state.read(cx).delegate().edits().count()
    }

    /// The editability metadata of the displayed result.
    pub fn editability(&self, cx: &App) -> Editability {
        self.state.read(cx).delegate().result().editability.clone()
    }

    /// Cancels any inline editor and discards every pending edit without touching focus.
    pub fn reset_editing_state(&self, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            table.delegate_mut().reset_editing_state();
            cx.notify();
        });
    }

    /// Cancels editing, clears pending edits and marks the result non-editable.
    pub fn invalidate_editing(&self, reason: &str, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            table.delegate_mut().invalidate_editing(reason);
            cx.notify();
        });
    }

    /// Discards every pending edit.
    pub fn revert_edits(&self, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            table.delegate_mut().revert_edits();
            cx.notify();
        });
    }

    /// Replaces result cells with read-back values after a successful submit.
    pub fn apply_readback(&self, values: &[(usize, usize, CellValue)], cx: &mut App) {
        self.state.update(cx, |table, cx| {
            table.delegate_mut().apply_readback(values);
            cx.notify();
        });
    }

    /// Selects a whole row and scrolls it into view.
    pub fn select_row(&self, row_ix: usize, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            table.set_selected_row(row_ix, cx);
            table.scroll_to_row(row_ix, cx);
        });
    }

    /// Commits the active inline editor, if any, and returns focus to the grid.
    pub fn commit_active_editor(&self, window: &mut Window, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            commit_active_editor_in_table(table, true, window, cx);
        });
    }

    /// Cancels the active inline editor, if any.
    pub fn cancel_active_editor(&self, window: &mut Window, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            cancel_active_editor_in_table(table, window, cx);
        });
    }

    /// Starts inline editing for data cell `(row_ix, data_col)`.
    ///
    /// Returns a human-readable reason when the cell cannot be edited.
    pub fn start_cell_edit(
        &self,
        row_ix: usize,
        data_col: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<(), String> {
        self.state.update(cx, |table, cx| {
            if table.delegate().active_editor.is_some() {
                return Err("Finish editing the current cell first".to_string());
            }
            let seed = table.delegate().edit_precheck(row_ix, data_col)?;

            // The table selection overlay paints above cell content, so clear it before the inline
            // editor opens.
            table.clear_selection(cx);

            let seed_for_input = seed.clone();
            let input = cx.new(|cx| InputState::new(window, cx).default_value(seed_for_input));
            input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
            let subscription = cx.subscribe_in(
                &input,
                window,
                |table: &mut TableState<ResultTableDelegate>,
                 _: &Entity<InputState>,
                 event: &InputEvent,
                 window,
                 cx| match event {
                    InputEvent::PressEnter { .. } => {
                        commit_active_editor_in_table(table, true, window, cx);
                    }
                    InputEvent::Blur => {
                        // Focus moved to another control (SQL editor, toolbar, ...). Keep it there.
                        commit_active_editor_in_table(table, false, window, cx);
                    }
                    InputEvent::Change | InputEvent::Focus => {}
                },
            );
            table.delegate_mut().active_editor = Some(ActiveEditor {
                row: row_ix,
                col: data_col,
                seed,
                input,
                _sub: subscription,
            });
            cx.notify();
            Ok(())
        })
    }

    /// Starts inline editing on the selected data cell (`F2`).
    pub fn start_selected_cell_edit(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<(), String> {
        let Some((row_ix, data_col)) = self.selected_data_cell(cx) else {
            return Err("Select a cell to edit".to_string());
        };
        self.start_cell_edit(row_ix, data_col, window, cx)
    }

    /// Sets the selected cell to `NULL` (`Ctrl+Delete`).
    pub fn set_selected_cell_null(&self, cx: &mut App) -> Result<(), String> {
        self.state.update(cx, |table, cx| {
            if table.delegate().has_active_editor() {
                return Ok(());
            }
            let Some((row_ix, col_ix)) = table.selected_cell() else {
                return Err("Select a cell to set NULL".to_string());
            };
            let Some(data_col) = col_ix.checked_sub(1) else {
                return Err("Select a data cell to set NULL".to_string());
            };
            let original = table.delegate().set_null_precheck(row_ix, data_col)?;
            table
                .delegate_mut()
                .edits
                .set(row_ix, data_col, &original, EditValue::Null);
            cx.notify();
            Ok(())
        })
    }

    /// Whether the selected cell can be set to `NULL`.
    pub fn can_set_selected_cell_null(&self, cx: &App) -> bool {
        let table = self.state.read(cx);
        let delegate = table.delegate();
        if delegate.has_active_editor() {
            return false;
        }
        let Some((row_ix, col_ix)) = table.selected_cell() else {
            return false;
        };
        let Some(data_col) = col_ix.checked_sub(1) else {
            return false;
        };
        delegate.can_set_null(row_ix, data_col)
    }

    /// Clears the current cell or row selection.
    pub fn clear_selection(&self, cx: &mut App) {
        self.state.update(cx, |table, cx| table.clear_selection(cx));
    }

    /// The current selection as one value.
    pub fn selection(&self, cx: &App) -> TableSelection {
        self.state.read(cx).selection()
    }

    /// The selected grid cell as `(row_ix, col_ix)`, where column zero is `#`.
    pub fn selected_cell(&self, cx: &App) -> Option<(usize, usize)> {
        self.state.read(cx).selected_cell()
    }

    /// The selected cell mapped to data coordinates `(row_ix, data_col)`.
    pub fn selected_data_cell(&self, cx: &App) -> Option<(usize, usize)> {
        self.selected_cell(cx)
            .and_then(|(row_ix, col_ix)| col_ix.checked_sub(1).map(|data_col| (row_ix, data_col)))
    }

    /// The selected row index, when a whole row is selected.
    pub fn selected_row(&self, cx: &App) -> Option<usize> {
        self.state.read(cx).selected_row()
    }

    /// The table focus handle, used to route keyboard shortcuts to the grid.
    pub fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.state.focus_handle(cx)
    }

    /// Copies the current selection the way `CopyCell` does: a selected cell copies its full
    /// clipboard text, and a selected row copies the row as TSV.
    pub fn copy_selected_cell(&self, cx: &mut App) -> Option<String> {
        let text = {
            let state = self.state.read(cx);
            match state.selection() {
                TableSelection::Cell(row_ix, col_ix) if col_ix >= 1 => {
                    state.delegate().clipboard_cell_text(row_ix, col_ix)
                }
                TableSelection::Row(row_ix) => state.delegate().clipboard_row_text(row_ix),
                _ => None,
            }
        }?;
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        Some(text)
    }

    /// Copies the selected row (from either a cell selection or a row selection) as TSV.
    pub fn copy_selected_row(&self, cx: &mut App) -> Option<String> {
        let row_ix = {
            let state = self.state.read(cx);
            match state.selection() {
                TableSelection::Cell(row_ix, _) | TableSelection::Row(row_ix) => Some(row_ix),
                _ => None,
            }
        }?;
        let text = self.state.read(cx).delegate().clipboard_row_text(row_ix)?;
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::Focusable as _;
    use gpui_kit::component::Sizable as _;
    use gpui_kit::component::input::{Input, InputState};
    use gpui_kit::component::table::{DataTable, TableEvent, TableSelection, TableState};
    use gpui_kit::prelude::*;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        Context, ElementId, Entity, IntoElement, Render, Subscription, TestAppContext,
        VisualTestContext, Window, div, px,
    };
    use kestrel_core::{
        CellValue, ColumnMeta, Dialect, EditColumn, EditTarget, EditValue, Editability,
        TabularResult, ValueClass,
    };

    use super::{
        CopyCell, CopyRow, DATA_COLUMN_MAX_WIDTH, INITIAL_COLUMN_MAX_WIDTH, INITIAL_SAMPLE_ROWS,
        MAX_PREVIEW_CHARS, ResultTable, ResultTableDelegate, SetCellNull, StartCellEdit,
        display_cell, measure_column_width, measure_column_width_with_edits, row_number_width,
        truncate_preview,
    };
    use crate::shortcuts;

    fn column(name: &str, type_name: Option<&str>) -> ColumnMeta {
        ColumnMeta {
            name: name.to_string(),
            type_name: type_name.map(str::to_string),
            nullable: None,
        }
    }

    fn result(columns: &[&str], rows: Vec<Vec<CellValue>>) -> TabularResult {
        TabularResult::new(
            columns.iter().map(|name| column(name, None)).collect(),
            rows,
        )
    }

    fn edit_target() -> Arc<EditTarget> {
        Arc::new(EditTarget {
            dialect: Dialect::Postgres,
            database: None,
            schema: "public".to_string(),
            table: "users".to_string(),
            columns: vec![
                Some(EditColumn {
                    name: "id".to_string(),
                    sql_type: "integer".to_string(),
                    class: ValueClass::Integer,
                    nullable: false,
                    editable: Err("primary key columns cannot be edited".to_string()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "name".to_string(),
                    sql_type: "text".to_string(),
                    class: ValueClass::Text,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "score".to_string(),
                    sql_type: "integer".to_string(),
                    class: ValueClass::Integer,
                    nullable: false,
                    editable: Ok(()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "note".to_string(),
                    sql_type: "text".to_string(),
                    class: ValueClass::Text,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
            ],
            key: vec![0],
        })
    }

    fn editable_result() -> TabularResult {
        let mut result = TabularResult::new(
            vec![
                column("id", Some("int4")),
                column("name", Some("text")),
                column("score", Some("int4")),
                column("note", Some("text")),
            ],
            vec![
                vec![
                    CellValue::Int(1),
                    CellValue::text("Alice"),
                    CellValue::Int(10),
                    CellValue::text("line1\nline2"),
                ],
                vec![
                    CellValue::Int(2),
                    CellValue::Null,
                    CellValue::Int(20),
                    CellValue::text("plain"),
                ],
            ],
        );
        result.editability = Editability::Editable(edit_target());
        result
    }

    /// The component gives every body cell this stable id; tests click cells through it.
    fn cell_id(row_ix: usize, col_ix: usize) -> ElementId {
        ElementId::from(("table-cell", ((row_ix as u64) << 32) | col_ix as u64))
    }

    struct ResultTableHarness {
        table: ResultTable,
        other_input: Entity<InputState>,
        last_error: Option<String>,
        _table_events: Subscription,
    }

    impl ResultTableHarness {
        fn on_copy_cell(&mut self, _: &CopyCell, _: &mut Window, cx: &mut Context<Self>) {
            self.table.copy_selected_cell(cx);
        }

        fn on_copy_row(&mut self, _: &CopyRow, _: &mut Window, cx: &mut Context<Self>) {
            self.table.copy_selected_row(cx);
        }

        fn on_start_cell_edit(
            &mut self,
            _: &StartCellEdit,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) {
            if let Err(message) = self.table.start_selected_cell_edit(window, cx) {
                self.last_error = Some(message);
            }
        }

        fn on_set_cell_null(&mut self, _: &SetCellNull, _: &mut Window, cx: &mut Context<Self>) {
            if let Err(message) = self.table.set_selected_cell_null(cx) {
                self.last_error = Some(message);
            }
        }
    }

    impl Render for ResultTableHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .key_context("SqlResultGrid")
                .on_action(cx.listener(Self::on_copy_cell))
                .on_action(cx.listener(Self::on_copy_row))
                .on_action(cx.listener(Self::on_start_cell_edit))
                .on_action(cx.listener(Self::on_set_cell_null))
                .child(
                    DataTable::new(self.table.state())
                        .stripe(true)
                        .bordered(true),
                )
                .child(
                    div()
                        .h(px(30.))
                        .child(Input::new(&self.other_input).small()),
                )
        }
    }

    fn build_harness(
        cx: &mut TestAppContext,
        result: TabularResult,
    ) -> (Entity<ResultTableHarness>, &mut VisualTestContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        cx.add_window_view(move |window, cx| {
            let table = ResultTable::new(Arc::new(result), window, cx);
            let table_events = cx.subscribe_in(
                table.state(),
                window,
                |harness: &mut ResultTableHarness, _, event: &TableEvent, window, cx| {
                    if let TableEvent::DoubleClickedCell(row_ix, col_ix) = event
                        && let Some(data_col) = col_ix.checked_sub(1)
                        && let Err(message) =
                            harness.table.start_cell_edit(*row_ix, data_col, window, cx)
                    {
                        harness.last_error = Some(message);
                    }
                },
            );
            let other_input = cx.new(|cx| InputState::new(window, cx).placeholder("other"));
            ResultTableHarness {
                table,
                other_input,
                last_error: None,
                _table_events: table_events,
            }
        })
    }

    #[test]
    fn null_and_bytes_have_fixed_labels() {
        let null = display_cell(&CellValue::Null);
        assert_eq!(null.text, "NULL");
        assert!(!null.numeric);

        let bytes = display_cell(&CellValue::Bytes(Arc::from(&[1u8, 2, 3][..])));
        assert_eq!(bytes.text, "<3 bytes>");
        assert!(!bytes.numeric);

        assert_eq!(
            display_cell(&CellValue::Bytes(Arc::from(&[][..]))).text,
            "<0 bytes>"
        );
    }

    #[test]
    fn numbers_are_numeric_and_not_truncated() {
        let int = display_cell(&CellValue::Int(-42));
        assert_eq!(int.text, "-42");
        assert!(int.numeric);

        let float = display_cell(&CellValue::Float(1.5));
        assert_eq!(float.text, "1.5");
        assert!(float.numeric);

        let bool_value = display_cell(&CellValue::Bool(true));
        assert_eq!(bool_value.text, "true");
        assert!(!bool_value.numeric);
    }

    #[test]
    fn multiline_text_keeps_only_the_first_line() {
        assert_eq!(truncate_preview("first\nsecond\nthird"), "first");
        assert_eq!(truncate_preview("first\r\nsecond"), "first");
        assert_eq!(truncate_preview("single line"), "single line");
        assert_eq!(truncate_preview(""), "");
    }

    #[test]
    fn long_text_is_ellipsized_at_the_limit() {
        let limit = "a".repeat(MAX_PREVIEW_CHARS);
        assert_eq!(truncate_preview(&limit), limit, "exactly the limit stays");

        let longer = "b".repeat(MAX_PREVIEW_CHARS + 20);
        let preview = truncate_preview(&longer);
        assert_eq!(preview.chars().count(), MAX_PREVIEW_CHARS + 1);
        assert!(preview.ends_with('…'));
        assert_eq!(&preview[..MAX_PREVIEW_CHARS], "b".repeat(MAX_PREVIEW_CHARS));
    }

    #[test]
    fn unicode_is_truncated_on_character_boundaries() {
        let text = "ş".repeat(MAX_PREVIEW_CHARS + 1);
        let preview = truncate_preview(&text);
        assert_eq!(preview.chars().count(), MAX_PREVIEW_CHARS + 1);
        assert!(preview.ends_with('…'));
    }

    #[test]
    fn display_cell_previews_multiline_text() {
        let display = display_cell(&CellValue::text("line one\nline two"));
        assert_eq!(display.text, "line one");
        assert!(!display.numeric);
    }

    #[test]
    fn initial_widths_fit_common_values_and_stay_compact_for_short_ones() {
        let uuid = "e72e3f6d-8c4b-4a1e-9f0d-2b7c9a1e5f33";
        let timestamp = "2026-12-14 10:40:05.123456";
        let email = "alice.smith@example-corp.com";
        let result = TabularResult::new(
            vec![
                column("user_id", Some("uuid")),
                column("created_at", Some("timestamp")),
                column("email", Some("text")),
                column("count", Some("int4")),
                column("ok", Some("bool")),
            ],
            vec![vec![
                CellValue::text(uuid),
                CellValue::text(timestamp),
                CellValue::text(email),
                CellValue::Int(42),
                CellValue::Bool(true),
            ]],
        );
        let width = |data_col| {
            measure_column_width(
                &result,
                data_col,
                Some(INITIAL_SAMPLE_ROWS),
                INITIAL_COLUMN_MAX_WIDTH,
            )
        };

        let uuid_width = width(0);
        assert!(uuid_width >= px(280.), "uuid column is {uuid_width:?}");
        assert!(uuid_width <= INITIAL_COLUMN_MAX_WIDTH);
        let timestamp_width = width(1);
        assert!(
            timestamp_width >= px(200.),
            "timestamp column is {timestamp_width:?}"
        );
        let email_width = width(2);
        assert!(email_width >= px(240.), "email column is {email_width:?}");
        let int_width = width(3);
        assert!(
            (px(90.)..=px(120.)).contains(&int_width),
            "int column is {int_width:?}"
        );
        let bool_width = width(4);
        assert!(
            (px(90.)..=px(120.)).contains(&bool_width),
            "bool column is {bool_width:?}"
        );
    }

    #[test]
    fn long_header_name_and_type_fit_without_truncation() {
        let result = TabularResult::new(
            vec![column("assigned_by_user_id", Some("uuid"))],
            vec![vec![CellValue::Null]],
        );
        let width = measure_column_width(
            &result,
            0,
            Some(INITIAL_SAMPLE_ROWS),
            INITIAL_COLUMN_MAX_WIDTH,
        );
        // 19 name chars + 4 type chars + gap + padding needs roughly 222 px.
        assert!(width >= px(220.), "long header column is {width:?}");
        assert!(width <= INITIAL_COLUMN_MAX_WIDTH);

        let short_header =
            TabularResult::new(vec![column("x", Some("uuid"))], vec![vec![CellValue::Null]]);
        let short_width = measure_column_width(
            &short_header,
            0,
            Some(INITIAL_SAMPLE_ROWS),
            INITIAL_COLUMN_MAX_WIDTH,
        );
        assert!(width > short_width);
    }

    #[test]
    fn huge_text_column_is_capped_on_load_and_expands_when_fit() {
        let result = TabularResult::new(
            vec![column("payload", Some("text"))],
            vec![vec![CellValue::text("x".repeat(2000))]],
        );
        let initial = measure_column_width(
            &result,
            0,
            Some(INITIAL_SAMPLE_ROWS),
            INITIAL_COLUMN_MAX_WIDTH,
        );
        assert_eq!(initial, INITIAL_COLUMN_MAX_WIDTH);

        let fitted = measure_column_width(&result, 0, None, DATA_COLUMN_MAX_WIDTH);
        assert_eq!(fitted, DATA_COLUMN_MAX_WIDTH);

        let medium = TabularResult::new(
            vec![column("payload", Some("text"))],
            vec![vec![CellValue::text("y".repeat(60))]],
        );
        let medium_initial = measure_column_width(
            &medium,
            0,
            Some(INITIAL_SAMPLE_ROWS),
            INITIAL_COLUMN_MAX_WIDTH,
        );
        let medium_fitted = measure_column_width(&medium, 0, None, DATA_COLUMN_MAX_WIDTH);
        assert_eq!(medium_initial, INITIAL_COLUMN_MAX_WIDTH);
        assert!(medium_fitted > INITIAL_COLUMN_MAX_WIDTH);
        assert!(medium_fitted < DATA_COLUMN_MAX_WIDTH);
    }

    #[test]
    fn initial_sample_ignores_rows_past_the_sample_limit() {
        let mut rows = vec![vec![CellValue::text("short")]; INITIAL_SAMPLE_ROWS + 1];
        rows[INITIAL_SAMPLE_ROWS][0] = CellValue::text("w".repeat(80));
        let result = TabularResult::new(vec![column("payload", Some("text"))], rows);

        let initial = measure_column_width(
            &result,
            0,
            Some(INITIAL_SAMPLE_ROWS),
            INITIAL_COLUMN_MAX_WIDTH,
        );
        let full = measure_column_width(&result, 0, None, DATA_COLUMN_MAX_WIDTH);
        assert!(initial < px(200.), "initial width is {initial:?}");
        assert!(full > px(600.), "full width is {full:?}");
        assert!(full > initial);
    }

    #[test]
    fn row_number_width_scales_with_row_count() {
        assert_eq!(row_number_width(1), px(40.));
        assert_eq!(row_number_width(5000), px(56.));
        assert_eq!(row_number_width(10_000), px(64.));
    }

    #[gpui_kit::test]
    fn fit_col_resizes_columns_to_their_loaded_content(cx: &mut TestAppContext) {
        let uuid = "e72e3f6d-8c4b-4a1e-9f0d-2b7c9a1e5f33";
        let huge = "x".repeat(2000);
        let result = Arc::new(TabularResult::new(
            vec![
                column("user_id", Some("uuid")),
                column("payload", Some("text")),
                column("ok", Some("bool")),
            ],
            vec![vec![
                CellValue::text(uuid),
                CellValue::text(huge),
                CellValue::Bool(true),
            ]],
        ));
        cx.update(gpui_kit::init);
        let window = cx.add_window({
            let result = result.clone();
            move |window, cx| TableState::new(ResultTableDelegate::new(result), window, cx)
        });

        let (row_width, uuid_width, payload_width, bool_width) = window
            .update(cx, |table, _, _| {
                (
                    table.col_width(0).expect("row-number column"),
                    table.col_width(1).expect("uuid column"),
                    table.col_width(2).expect("payload column"),
                    table.col_width(3).expect("bool column"),
                )
            })
            .expect("the table window is alive");

        assert_eq!(row_width, row_number_width(1));
        assert_eq!(
            uuid_width,
            measure_column_width(
                &result,
                0,
                Some(INITIAL_SAMPLE_ROWS),
                INITIAL_COLUMN_MAX_WIDTH,
            )
        );
        assert!(uuid_width >= px(280.), "uuid column is {uuid_width:?}");
        assert_eq!(payload_width, INITIAL_COLUMN_MAX_WIDTH);
        assert!((px(90.)..=px(120.)).contains(&bool_width));

        let fitted_uuid = window
            .update(cx, |table, window, cx| {
                assert!(table.fit_col(1, window, cx));
                table.col_width(1).expect("uuid column")
            })
            .expect("the table window is alive");
        assert_eq!(
            fitted_uuid,
            measure_column_width(&result, 0, None, DATA_COLUMN_MAX_WIDTH)
        );
        assert!(fitted_uuid >= px(280.));

        let fitted_bool = window
            .update(cx, |table, window, cx| {
                assert!(table.fit_col(3, window, cx));
                table.col_width(3).expect("bool column")
            })
            .expect("the table window is alive");
        assert_eq!(
            fitted_bool,
            measure_column_width(&result, 2, None, DATA_COLUMN_MAX_WIDTH)
        );
        assert!((px(90.)..=px(120.)).contains(&fitted_bool));

        let fitted_payload = window
            .update(cx, |table, window, cx| {
                assert!(table.fit_col(2, window, cx));
                table.col_width(2).expect("payload column")
            })
            .expect("the table window is alive");
        assert_eq!(fitted_payload, DATA_COLUMN_MAX_WIDTH);

        let (fitted_row, row_changed) = window
            .update(cx, |table, window, cx| {
                let fitted = table.fit_col(0, window, cx);
                (table.col_width(0).expect("row-number column"), fitted)
            })
            .expect("the table window is alive");
        assert!(!row_changed);
        assert_eq!(fitted_row, row_width);
    }

    #[gpui_kit::test]
    fn copy_cell_action_writes_the_exact_full_value_to_clipboard(cx: &mut TestAppContext) {
        let long = format!("{}\nsecond line", "x".repeat(250));
        let result = result(&["payload"], vec![vec![CellValue::text(long.clone())]]);
        let (harness, vcx) = build_harness(cx, result);

        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click(cell_id(0, 1), cx));
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selected_cell(cx)),
            Some((0, 1))
        );

        vcx.update(|window, cx| window.press(shortcuts::COPY_CELL, cx));
        let clipboard = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard.as_deref(), Some(long.as_str()));
    }

    #[gpui_kit::test]
    fn row_number_click_and_copy_actions_write_tsv(cx: &mut TestAppContext) {
        let result = result(
            &["a", "b", "c"],
            vec![
                vec![
                    CellValue::text("a\tb"),
                    CellValue::Null,
                    CellValue::text("say \"hi\""),
                ],
                vec![
                    CellValue::Int(1),
                    CellValue::Bool(true),
                    CellValue::text("x\ny"),
                ],
            ],
        );
        let (harness, vcx) = build_harness(cx, result);
        vcx.update(|window, cx| window.render_frame(cx));

        vcx.update(|window, cx| window.click(("result-row-select", 0usize), cx));
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selection(cx)),
            TableSelection::Row(0)
        );

        vcx.update(|window, cx| window.press(shortcuts::COPY_CELL, cx));
        let clipboard = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard.as_deref(), Some("\"a\tb\"\t\t\"say \"\"hi\"\"\""));

        // `CopyRow` copies the row of the selected cell as TSV too.
        vcx.update(|window, cx| window.click(cell_id(1, 2), cx));
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selection(cx)),
            TableSelection::Cell(1, 2)
        );
        vcx.update(|window, cx| window.press(shortcuts::COPY_ROW, cx));
        let clipboard = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard.as_deref(), Some("1\ttrue\t\"x\ny\""));
    }

    #[gpui_kit::test]
    fn keyboard_arrows_move_cell_selection_and_skip_the_row_number_column(cx: &mut TestAppContext) {
        let result = result(
            &["a", "b", "c"],
            vec![
                vec![CellValue::Int(1), CellValue::Int(2), CellValue::Int(3)],
                vec![CellValue::Int(4), CellValue::Int(5), CellValue::Int(6)],
            ],
        );
        let (harness, vcx) = build_harness(cx, result);
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click(cell_id(0, 1), cx));

        let selected = |vcx: &mut VisualTestContext| {
            harness.read_with(vcx, |harness, cx| harness.table.selected_cell(cx))
        };
        assert_eq!(selected(vcx), Some((0, 1)));

        vcx.update(|window, cx| window.press("right", cx));
        assert_eq!(selected(vcx), Some((0, 2)));
        vcx.update(|window, cx| window.press("down", cx));
        assert_eq!(selected(vcx), Some((1, 2)));
        vcx.update(|window, cx| window.press("left", cx));
        assert_eq!(selected(vcx), Some((1, 1)));
        // Moving left from the first data column wraps to the last data column, never `#`.
        vcx.update(|window, cx| window.press("left", cx));
        assert_eq!(selected(vcx), Some((1, 3)));
        vcx.update(|window, cx| window.press("right", cx));
        assert_eq!(selected(vcx), Some((1, 1)));
    }

    #[gpui_kit::test]
    fn escape_clears_the_current_selection(cx: &mut TestAppContext) {
        let result = result(
            &["a", "b"],
            vec![vec![CellValue::Int(1), CellValue::Int(2)]],
        );
        let (harness, vcx) = build_harness(cx, result);
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click(cell_id(0, 1), cx));
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selection(cx)),
            TableSelection::Cell(0, 1)
        );

        vcx.update(|window, cx| window.press("escape", cx));
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selection(cx)),
            TableSelection::None
        );
    }

    #[gpui_kit::test]
    fn loading_a_new_result_clears_the_previous_selection(cx: &mut TestAppContext) {
        let first = result(
            &["a"],
            vec![vec![CellValue::Int(1)], vec![CellValue::Int(2)]],
        );
        let (harness, vcx) = build_harness(cx, first);
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click(cell_id(0, 1), cx));
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selection(cx)),
            TableSelection::Cell(0, 1)
        );

        let next = result(&["b"], vec![vec![CellValue::text("fresh")]]);
        harness.update(vcx, |harness, cx| {
            harness.table.set_result(Arc::new(next), cx);
        });
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selection(cx)),
            TableSelection::None
        );
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selected_cell(cx)),
            None
        );
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selected_row(cx)),
            None
        );
    }

    #[gpui_kit::test]
    fn double_click_opens_inline_editor_and_enter_commits_once(cx: &mut TestAppContext) {
        let (harness, vcx) = build_harness(cx, editable_result());
        vcx.update(|window, cx| {
            window.activate_window();
            window.render_frame(cx);
        });
        let table_focus = harness.read_with(vcx, |harness, cx| harness.table.focus_handle(cx));
        vcx.update(|window, cx| window.double_click(cell_id(0, 2), cx));
        vcx.run_until_parked();
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.active_editor_cell(cx)),
            Some((0, 1))
        );
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selection(cx)),
            TableSelection::None
        );

        vcx.update(|window, cx| window.input("Bob", cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press("enter", cx));
        vcx.run_until_parked();

        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.active_editor_cell(cx)),
            None
        );
        assert_eq!(
            harness.read_with(vcx, |harness, cx| {
                harness.table.edits(cx).get(0, 1).cloned()
            }),
            Some(kestrel_core::EditValue::Text(Arc::from("Bob")))
        );
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selection(cx)),
            TableSelection::Cell(0, 2)
        );
        assert!(
            vcx.update(|window, _| table_focus.is_focused(window)),
            "committing returns focus to the result grid"
        );
    }

    #[gpui_kit::test]
    fn blur_commits_the_inline_edit_once(cx: &mut TestAppContext) {
        let (harness, vcx) = build_harness(cx, editable_result());
        vcx.update(|window, cx| {
            window.activate_window();
            window.render_frame(cx);
        });
        vcx.update(|window, cx| window.double_click(cell_id(0, 2), cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.input("Zed", cx));
        vcx.run_until_parked();
        let table_handle = harness.read_with(vcx, |harness, cx| harness.table.focus_handle(cx));
        vcx.update(|window, cx| {
            window.focus(&table_handle, cx);
            window.render_frame(cx);
        });
        vcx.run_until_parked();

        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.active_editor_cell(cx)),
            None
        );
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.edits(cx).count()),
            1
        );
        assert_eq!(
            harness.read_with(vcx, |harness, cx| {
                harness.table.edits(cx).get(0, 1).cloned()
            }),
            Some(EditValue::Text(Arc::from("Zed")))
        );
    }

    #[gpui_kit::test]
    fn blur_commits_the_edit_without_stealing_focus_from_another_input(cx: &mut TestAppContext) {
        let (harness, vcx) = build_harness(cx, editable_result());
        vcx.update(|window, cx| {
            window.activate_window();
            window.render_frame(cx);
        });
        vcx.update(|window, cx| window.double_click(cell_id(0, 2), cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.input("Zed", cx));
        vcx.run_until_parked();

        let (other_input, other_focus) = harness.read_with(vcx, |harness, cx| {
            (
                harness.other_input.clone(),
                harness.other_input.focus_handle(cx),
            )
        });
        vcx.update(|window, cx| {
            other_input.update(cx, |input, cx| input.focus(window, cx));
            window.render_frame(cx);
        });
        vcx.run_until_parked();

        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.active_editor_cell(cx)),
            None
        );
        assert_eq!(
            harness.read_with(vcx, |harness, cx| {
                harness.table.edits(cx).get(0, 1).cloned()
            }),
            Some(EditValue::Text(Arc::from("Zed"))),
            "blur must still record the edited value"
        );
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selection(cx)),
            TableSelection::None,
            "blur must not reselect the edited cell"
        );
        assert!(
            vcx.update(|window, _| other_focus.is_focused(window)),
            "blur must not steal focus back to the result grid"
        );
    }

    #[gpui_kit::test]
    fn escape_cancels_the_inline_edit_without_recording_changes(cx: &mut TestAppContext) {
        let (harness, vcx) = build_harness(cx, editable_result());
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.double_click(cell_id(0, 2), cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.input("Zed", cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press("escape", cx));
        vcx.run_until_parked();

        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.active_editor_cell(cx)),
            None
        );
        assert!(harness.read_with(vcx, |harness, cx| harness.table.edits(cx).is_empty()));
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.selection(cx)),
            TableSelection::Cell(0, 2)
        );
    }

    #[gpui_kit::test]
    fn opening_a_null_cell_and_pressing_enter_leaves_it_null(cx: &mut TestAppContext) {
        let (harness, vcx) = build_harness(cx, editable_result());
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.double_click(cell_id(1, 2), cx));
        vcx.run_until_parked();
        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.active_editor_cell(cx)),
            Some((1, 1))
        );
        vcx.update(|window, cx| window.press("enter", cx));
        vcx.run_until_parked();

        assert!(
            harness.read_with(vcx, |harness, cx| harness.table.edits(cx).is_empty()),
            "an unchanged NULL cell must not become an edit"
        );
        assert_eq!(
            harness.read_with(vcx, |harness, cx| {
                harness.table.state().read(cx).delegate().cell_value(1, 1)
            }),
            Some(CellValue::Null)
        );
    }

    #[gpui_kit::test]
    fn f2_starts_editing_the_selected_cell(cx: &mut TestAppContext) {
        let (harness, vcx) = build_harness(cx, editable_result());
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click(cell_id(1, 2), cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press("f2", cx));
        vcx.run_until_parked();

        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.active_editor_cell(cx)),
            Some((1, 1))
        );
    }

    #[gpui_kit::test]
    fn ctrl_delete_inside_the_editor_stays_delete_word(cx: &mut TestAppContext) {
        let (harness, vcx) = build_harness(cx, editable_result());
        vcx.update(|window, cx| {
            window.activate_window();
            window.render_frame(cx);
        });
        vcx.update(|window, cx| window.double_click(cell_id(0, 2), cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press(shortcuts::SET_CELL_NULL, cx));
        vcx.run_until_parked();

        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.active_editor_cell(cx)),
            Some((0, 1)),
            "Ctrl+Delete inside the cell editor must not invoke SetCellNull"
        );
        assert!(
            harness.read_with(vcx, |harness, cx| harness.table.edits(cx).is_empty()),
            "Ctrl+Delete inside the editor edits the input text, not the cell buffer"
        );
    }

    #[gpui_kit::test]
    fn double_click_does_nothing_on_read_only_results(cx: &mut TestAppContext) {
        let (harness, vcx) = build_harness(cx, editable_result());
        harness.update(vcx, |harness, cx| {
            harness.table.set_read_only(true, cx);
        });
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.double_click(cell_id(0, 2), cx));
        vcx.run_until_parked();

        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.active_editor_cell(cx)),
            None
        );
        assert!(harness.read_with(vcx, |harness, cx| harness.table.edits(cx).is_empty()));
    }

    #[gpui_kit::test]
    fn double_click_does_nothing_when_editing_is_unavailable(cx: &mut TestAppContext) {
        let mut result = editable_result();
        result.editability =
            Editability::Unavailable("query does not select columns from a table".to_string());
        let (harness, vcx) = build_harness(cx, result);
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.double_click(cell_id(0, 2), cx));
        vcx.run_until_parked();

        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.active_editor_cell(cx)),
            None
        );
        assert!(
            harness
                .read_with(vcx, |harness, _| harness.last_error.clone())
                .is_some_and(|message| message.contains("does not select columns"))
        );
    }

    #[gpui_kit::test]
    fn multiline_cells_refuse_inline_editing_with_a_notice(cx: &mut TestAppContext) {
        let (harness, vcx) = build_harness(cx, editable_result());
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.double_click(cell_id(0, 4), cx));
        vcx.run_until_parked();

        assert_eq!(
            harness.read_with(vcx, |harness, cx| harness.table.active_editor_cell(cx)),
            None
        );
        assert!(
            harness
                .read_with(vcx, |harness, _| harness.last_error.clone())
                .is_some_and(|message| message.contains("Multi-line"))
        );
    }

    #[gpui_kit::test]
    fn ctrl_delete_sets_a_nullable_cell_to_null_and_rejects_non_nullable(cx: &mut TestAppContext) {
        let (harness, vcx) = build_harness(cx, editable_result());
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click(cell_id(0, 2), cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press(shortcuts::SET_CELL_NULL, cx));
        vcx.run_until_parked();

        assert_eq!(
            harness.read_with(vcx, |harness, cx| {
                harness.table.edits(cx).get(0, 1).cloned()
            }),
            Some(EditValue::Null)
        );
        assert_eq!(
            harness.read_with(vcx, |harness, cx| {
                harness.table.state().read(cx).delegate().cell_value(0, 1)
            }),
            Some(CellValue::Null)
        );

        vcx.update(|window, cx| window.click(cell_id(0, 3), cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press(shortcuts::SET_CELL_NULL, cx));
        vcx.run_until_parked();
        assert_eq!(
            harness.read_with(vcx, |harness, cx| {
                harness.table.edits(cx).get(0, 2).cloned()
            }),
            None
        );
        assert!(
            harness
                .read_with(vcx, |harness, _| harness.last_error.clone())
                .is_some_and(|message| message.contains("not nullable"))
        );
    }

    #[gpui_kit::test]
    fn pending_values_are_used_for_copy_and_column_fitting(cx: &mut TestAppContext) {
        let (harness, vcx) = build_harness(cx, editable_result());
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.double_click(cell_id(0, 2), cx));
        vcx.run_until_parked();
        let long_text = "A very long replacement name for fitting";
        vcx.update(|window, cx| window.input(long_text, cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press("enter", cx));
        vcx.run_until_parked();

        vcx.update(|window, cx| window.press(shortcuts::COPY_CELL, cx));
        let clipboard = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard.as_deref(), Some(long_text));

        let expected_width = harness.read_with(vcx, |harness, cx| {
            let state = harness.table.state().read(cx);
            let delegate = state.delegate();
            measure_column_width_with_edits(
                &delegate.result,
                Some(&delegate.edits),
                1,
                None,
                DATA_COLUMN_MAX_WIDTH,
            )
        });
        let original_width =
            measure_column_width(&editable_result(), 1, None, DATA_COLUMN_MAX_WIDTH);
        assert!(expected_width > original_width);
        let fitted_width = vcx.update(|window, cx| {
            let table_state = harness.read(cx).table.state().clone();
            table_state.update(cx, |table, cx| {
                assert!(table.fit_col(2, window, cx));
                table.col_width(2)
            })
        });
        assert!(fitted_width.is_some_and(|width| width >= expected_width));
    }
}
