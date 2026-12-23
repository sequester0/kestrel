//! Custom GPUI element that paints an [`alacritty_terminal`] grid and dispatches terminal input.
//!
//! The element snapshots the visible grid into a flat frame buffer while holding the terminal lock
//! only briefly, then releases the lock before shaping or painting any glyphs. Mouse listeners,
//! focus handling and the [`EntityInputHandler`] are registered during paint so text input (IME,
//! composed characters and Turkish Q AltGr glyphs) arrives through `replace_text_in_range`.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_terminal::TermHandle;
use kestrel_terminal::alacritty_terminal::grid::Indexed;
use kestrel_terminal::alacritty_terminal::index::Point as TermPoint;
use kestrel_terminal::alacritty_terminal::selection::SelectionRange;
use kestrel_terminal::alacritty_terminal::term::TermMode;
use kestrel_terminal::alacritty_terminal::term::cell::{Cell, Flags};
use kestrel_terminal::alacritty_terminal::vte::ansi::{CursorShape, Rgb};

use super::palette::AnsiPalette;
use super::{K8sTerminalPanel, PointerGeometry};

/// Terminal font size in logical pixels.
pub(crate) const TERMINAL_FONT_SIZE: Pixels = px(13.);
/// Multiplier applied to the font size to derive the terminal row height.
pub(crate) const TERMINAL_LINE_HEIGHT_FACTOR: f32 = 1.35;

/// One visible grid cell after palette and style resolution.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameCell {
    pub(crate) ch: char,
    pub(crate) fg: Rgb,
    pub(crate) bg: Rgb,
    pub(crate) selected: bool,
    pub(crate) bold: bool,
    pub(crate) italic: bool,
    pub(crate) underline: bool,
    pub(crate) strikeout: bool,
    pub(crate) hidden: bool,
    pub(crate) wide: bool,
    pub(crate) spacer: bool,
}

impl Default for FrameCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: Rgb { r: 0, g: 0, b: 0 },
            bg: Rgb { r: 0, g: 0, b: 0 },
            selected: false,
            bold: false,
            italic: false,
            underline: false,
            strikeout: false,
            hidden: false,
            wide: false,
            spacer: false,
        }
    }
}

/// Immutable snapshot of the visible terminal surface for one frame.
#[derive(Debug, Clone)]
pub(crate) struct FrameSnapshot {
    pub(crate) cols: usize,
    pub(crate) rows: usize,
    pub(crate) cells: Vec<FrameCell>,
    pub(crate) cursor: Option<(usize, usize)>,
    pub(crate) cursor_shape: CursorShape,
    pub(crate) mode: TermMode,
    pub(crate) background: Rgb,
}

impl FrameSnapshot {
    pub(crate) fn cell(&self, row: usize, col: usize) -> Option<&FrameCell> {
        if row < self.rows && col < self.cols {
            Some(&self.cells[row * self.cols + col])
        } else {
            None
        }
    }
}

/// Snapshots `term` into a flat frame buffer. The terminal lock is released before returning.
pub(crate) fn snapshot_term(
    term: &TermHandle,
    palette: &AnsiPalette,
    cols: usize,
    rows: usize,
) -> FrameSnapshot {
    let cols = cols.max(2);
    let rows = rows.max(1);
    let mut cells = vec![
        FrameCell {
            fg: palette.foreground,
            bg: palette.background,
            ..FrameCell::default()
        };
        cols * rows
    ];

    let term_guard = term.lock();
    let content = term_guard.renderable_content();
    let mode = content.mode;
    let cursor_shape = content.cursor.shape;
    let display_offset = content.display_offset;
    let cursor_point = content.cursor.point;
    let selection = content.selection;
    let background = palette.background;

    let cursor = {
        let row = cursor_point.line.0 + display_offset as i32;
        if row >= 0 && (row as usize) < rows && cursor_point.column.0 < cols {
            Some((row as usize, cursor_point.column.0))
        } else {
            None
        }
    };

    for indexed in content.display_iter {
        let point = indexed.point;
        let row_i = point.line.0 + display_offset as i32;
        if row_i < 0 || row_i as usize >= rows || point.column.0 >= cols {
            continue;
        }
        let row = row_i as usize;
        let col = point.column.0;
        let cell = snapshot_cell(&indexed, point, selection.as_ref(), cursor_shape, palette);
        cells[row * cols + col] = cell;
    }
    // Release the terminal lock before any shaping or painting happens.
    drop(term_guard);

    FrameSnapshot {
        cols,
        rows,
        cells,
        cursor,
        cursor_shape,
        mode,
        background,
    }
}

fn snapshot_cell(
    indexed: &Indexed<&Cell>,
    point: TermPoint,
    selection: Option<&SelectionRange>,
    cursor_shape: CursorShape,
    palette: &AnsiPalette,
) -> FrameCell {
    let cell = indexed.cell;
    let flags = cell.flags;
    let mut fg = palette.resolve(cell.fg);
    let mut bg = palette.resolve(cell.bg);
    if flags.contains(Flags::INVERSE) {
        std::mem::swap(&mut fg, &mut bg);
    }
    if flags.contains(Flags::DIM) {
        fg = palette.dim(fg);
    }
    if flags.contains(Flags::HIDDEN) {
        fg = bg;
    }
    let selected = selection.is_some_and(|range| range.contains_cell(indexed, point, cursor_shape));
    FrameCell {
        ch: if cell.c.is_control() { ' ' } else { cell.c },
        fg,
        bg,
        selected,
        bold: flags.contains(Flags::BOLD),
        italic: flags.contains(Flags::ITALIC),
        underline: flags.intersects(Flags::ALL_UNDERLINES),
        strikeout: flags.contains(Flags::STRIKEOUT),
        hidden: flags.contains(Flags::HIDDEN),
        wide: flags.contains(Flags::WIDE_CHAR),
        spacer: flags.contains(Flags::WIDE_CHAR_SPACER)
            || flags.contains(Flags::LEADING_WIDE_CHAR_SPACER),
    }
}

/// Custom terminal surface element.
pub struct TerminalElement {
    view: Entity<K8sTerminalPanel>,
    focus_handle: FocusHandle,
    term: Option<TermHandle>,
    style: StyleRefinement,
}

impl TerminalElement {
    /// Creates a terminal surface bound to `view`.
    pub(crate) fn new(
        view: Entity<K8sTerminalPanel>,
        focus_handle: FocusHandle,
        term: Option<TermHandle>,
    ) -> Self {
        Self {
            view,
            focus_handle,
            term,
            style: StyleRefinement::default(),
        }
    }
}

impl Styled for TerminalElement {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl Element for TerminalElement {
    type RequestLayoutState = Style;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style.clone(), [], cx);
        (layout_id, style)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let theme = cx.theme();
        let palette = AnsiPalette::from_theme(theme);
        let selection_color = theme.selection.opacity(0.45);
        let mono_family = theme.mono_font_family.clone();
        let font_size = TERMINAL_FONT_SIZE;
        let line_height = px((font_size.as_f32() * TERMINAL_LINE_HEIGHT_FACTOR)
            .round()
            .max(1.0));

        let text_system = window.text_system().clone();
        let text_font = Font {
            family: mono_family.clone(),
            ..Font::default()
        };
        let font_id = text_system.resolve_font(&text_font);
        let cell_width = text_system
            .advance(font_id, font_size, 'm')
            .map(|size| size.width)
            .unwrap_or(px(font_size.as_f32() * 0.62))
            .max(px(1.0));
        let cell_height = line_height.max(px(1.0));

        let cols_f = bounds.size.width.as_f32() / cell_width.as_f32();
        let rows_f = bounds.size.height.as_f32() / cell_height.as_f32();
        let cols = (cols_f.floor() as i64).clamp(2, u16::MAX as i64) as u16;
        let rows = (rows_f.floor() as i64).clamp(1, u16::MAX as i64) as u16;
        let cell_w_u16 = cell_width.round().as_f32().clamp(1.0, u16::MAX as f32) as u16;
        let cell_h_u16 = cell_height.round().as_f32().clamp(1.0, u16::MAX as f32) as u16;

        self.view.update(cx, |panel, cx| {
            panel.report_grid_size(cols, rows, cell_w_u16, cell_h_u16, cx);
        });

        let snapshot = self
            .term
            .as_ref()
            .map(|term| snapshot_term(term, &palette, cols as usize, rows as usize));

        // Base terminal background.
        window.paint_quad(fill(bounds, palette.hsla(palette.background)));

        if let Some(frame) = &snapshot {
            let cw = cell_width.as_f32();
            let ch = cell_height.as_f32();

            // 1. Merged horizontal background runs.
            for row in 0..frame.rows {
                let mut col = 0;
                while col < frame.cols {
                    let Some(cell) = frame.cell(row, col) else {
                        break;
                    };
                    let bg = cell.bg;
                    let start = col;
                    col += 1;
                    while col < frame.cols && frame.cell(row, col).is_some_and(|next| next.bg == bg)
                    {
                        col += 1;
                    }
                    if bg != frame.background {
                        let x = bounds.origin.x + px(start as f32 * cw);
                        let y = bounds.origin.y + px(row as f32 * ch);
                        let width = px((col - start) as f32 * cw);
                        window.paint_quad(fill(
                            Bounds::new(point(x, y), size(width, cell_height)),
                            palette.hsla(bg),
                        ));
                    }
                }
            }

            // 2. Selection highlight runs.
            for row in 0..frame.rows {
                let mut col = 0;
                while col < frame.cols {
                    let Some(cell) = frame.cell(row, col) else {
                        break;
                    };
                    if !cell.selected {
                        col += 1;
                        continue;
                    }
                    let start = col;
                    while col < frame.cols && frame.cell(row, col).is_some_and(|next| next.selected)
                    {
                        col += 1;
                    }
                    let x = bounds.origin.x + px(start as f32 * cw);
                    let y = bounds.origin.y + px(row as f32 * ch);
                    let width = px((col - start) as f32 * cw);
                    window.paint_quad(fill(
                        Bounds::new(point(x, y), size(width, cell_height)),
                        selection_color,
                    ));
                }
            }

            // 3. Shaped text runs.
            for row in 0..frame.rows {
                let y = bounds.origin.y + px(row as f32 * ch);
                let mut col = 0;
                while col < frame.cols {
                    let Some(cell) = frame.cell(row, col).copied() else {
                        break;
                    };
                    if cell.spacer || cell.hidden || cell.ch == ' ' {
                        col += 1;
                        continue;
                    }
                    if cell.wide {
                        let x = bounds.origin.x + px(col as f32 * cw);
                        let mut text = String::new();
                        text.push(cell.ch);
                        let run = TextRun {
                            len: text.len(),
                            font: text_font_with_style(&text_font, cell.bold, cell.italic),
                            color: palette.hsla(cell.fg),
                            background_color: None,
                            underline: cell.underline.then_some(UnderlineStyle {
                                color: None,
                                thickness: px(1.0),
                                wavy: false,
                            }),
                            strikethrough: cell.strikeout.then_some(StrikethroughStyle {
                                thickness: px(1.0),
                                color: None,
                            }),
                        };
                        let shaped = text_system.shape_line(
                            SharedString::from(text),
                            font_size,
                            &[run],
                            None,
                        );
                        let _ = shaped.paint(
                            point(x, y),
                            cell_height,
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        );
                        col += 2;
                        continue;
                    }

                    let start = col;
                    let style_cell = cell;
                    let mut text = String::new();
                    while col < frame.cols {
                        let Some(next) = frame.cell(row, col).copied() else {
                            break;
                        };
                        if next.spacer
                            || next.wide
                            || next.hidden
                            || next.fg != style_cell.fg
                            || next.bold != style_cell.bold
                            || next.italic != style_cell.italic
                            || next.underline != style_cell.underline
                            || next.strikeout != style_cell.strikeout
                        {
                            break;
                        }
                        text.push(next.ch);
                        col += 1;
                    }
                    let trimmed = text.trim_end_matches(' ');
                    if trimmed.is_empty() {
                        continue;
                    }
                    let text = trimmed.to_string();
                    let run = TextRun {
                        len: text.len(),
                        font: text_font_with_style(&text_font, style_cell.bold, style_cell.italic),
                        color: palette.hsla(style_cell.fg),
                        background_color: None,
                        underline: style_cell.underline.then_some(UnderlineStyle {
                            color: None,
                            thickness: px(1.0),
                            wavy: false,
                        }),
                        strikethrough: style_cell.strikeout.then_some(StrikethroughStyle {
                            thickness: px(1.0),
                            color: None,
                        }),
                    };
                    let x = bounds.origin.x + px(start as f32 * cw);
                    let shaped = text_system.shape_line(
                        SharedString::from(text),
                        font_size,
                        &[run],
                        Some(cell_width),
                    );
                    let _ =
                        shaped.paint(point(x, y), cell_height, TextAlign::Left, None, window, cx);
                }
            }

            // 4. Cursor, respecting SHOW_CURSOR and focus state.
            let focused = self.focus_handle.is_focused(window);
            if let Some((row, col)) = frame.cursor
                && frame.mode.contains(TermMode::SHOW_CURSOR)
                && frame.cursor_shape != CursorShape::Hidden
            {
                let x = bounds.origin.x + px(col as f32 * cw);
                let y = bounds.origin.y + px(row as f32 * ch);
                let cursor_color = palette.hsla(palette.cursor);
                let cursor_bounds = Bounds::new(point(x, y), size(cell_width, cell_height));
                match frame.cursor_shape {
                    CursorShape::Block | CursorShape::HollowBlock => {
                        if focused && frame.cursor_shape == CursorShape::Block {
                            window.paint_quad(fill(cursor_bounds, cursor_color));
                            if let Some(cell) = frame.cell(row, col)
                                && !cell.spacer
                                && !cell.hidden
                                && cell.ch != ' '
                            {
                                let mut text = String::new();
                                text.push(cell.ch);
                                let run = TextRun {
                                    len: text.len(),
                                    font: text_font_with_style(&text_font, cell.bold, cell.italic),
                                    color: palette.hsla(palette.background),
                                    background_color: None,
                                    underline: None,
                                    strikethrough: None,
                                };
                                let shaped = text_system.shape_line(
                                    SharedString::from(text),
                                    font_size,
                                    &[run],
                                    None,
                                );
                                let _ = shaped.paint(
                                    point(x, y),
                                    cell_height,
                                    TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                );
                            }
                        } else {
                            let color = cursor_color.opacity(if focused { 1.0 } else { 0.55 });
                            paint_outline(window, cursor_bounds, color);
                        }
                    }
                    CursorShape::Beam => {
                        let beam = Bounds::new(point(x, y), size(px(2.0), cell_height));
                        window.paint_quad(fill(
                            beam,
                            cursor_color.opacity(if focused { 1.0 } else { 0.5 }),
                        ));
                    }
                    CursorShape::Underline => {
                        let line = Bounds::new(
                            point(x, y + cell_height - px(2.0)),
                            size(cell_width, px(2.0)),
                        );
                        window.paint_quad(fill(
                            line,
                            cursor_color.opacity(if focused { 1.0 } else { 0.5 }),
                        ));
                    }
                    CursorShape::Hidden => {}
                }
            }
        }

        // Text input handler: IME and printable text arrive here via `replace_text_in_range`.
        window.handle_input(
            &self.focus_handle,
            ElementInputHandler::new(bounds, self.view.clone()),
            cx,
        );

        // Mouse listeners are window-level so drag selection and wheel events keep working even
        // when the pointer briefly leaves the terminal bounds.
        let geometry = PointerGeometry {
            bounds,
            cell_width,
            cell_height,
            cols,
            rows,
        };
        let view = self.view.clone();
        let focus_handle = self.focus_handle.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if !phase.bubble()
                || event.button != MouseButton::Left
                || !geometry.bounds.contains(&event.position)
            {
                return;
            }
            focus_handle.focus(window, cx);
            let view = view.clone();
            view.update(cx, |panel, cx| {
                panel.on_mouse_down(event, geometry, cx);
            });
        });

        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
            if !phase.bubble() {
                return;
            }
            let view = view.clone();
            view.update(cx, |panel, cx| {
                panel.on_mouse_move(event, geometry, cx);
            });
        });

        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
            if !phase.bubble() || event.button != MouseButton::Left {
                return;
            }
            let view = view.clone();
            view.update(cx, |panel, cx| panel.on_mouse_up(cx));
        });

        let view = self.view.clone();
        window.on_mouse_event(move |event: &ScrollEvent, phase, _window, cx| {
            if !phase.bubble() || !geometry.bounds.contains(&event.position) {
                return;
            }
            let view = view.clone();
            view.update(cx, |panel, cx| {
                panel.on_scroll(event, geometry, cx);
            });
            cx.stop_propagation();
        });
    }
}

fn text_font_with_style(base: &Font, bold: bool, italic: bool) -> Font {
    let mut font = base.clone();
    if bold {
        font.weight = FontWeight::BOLD;
    }
    if italic {
        font.style = FontStyle::Italic;
    }
    font
}

fn paint_outline(window: &mut Window, bounds: Bounds<Pixels>, color: Hsla) {
    let thickness = px(1.0);
    let left = Bounds::new(bounds.origin, size(thickness, bounds.size.height));
    let right = Bounds::new(
        point(
            bounds.origin.x + bounds.size.width - thickness,
            bounds.origin.y,
        ),
        size(thickness, bounds.size.height),
    );
    let top = Bounds::new(bounds.origin, size(bounds.size.width, thickness));
    let bottom = Bounds::new(
        point(
            bounds.origin.x,
            bounds.origin.y + bounds.size.height - thickness,
        ),
        size(bounds.size.width, thickness),
    );
    for edge in [left, right, top, bottom] {
        window.paint_quad(fill(edge, color));
    }
}
