//! Low-level GPUI painting helpers shared by graph views.
//!
//! Every helper is designed to be called from a `canvas` paint callback, after the canvas
//! prepaint closure has saved its bounds and the viewport transform.

use gpui_kit::*;

use crate::graph::viewport::Viewport;

const BASE_DOT_SPACING: f32 = 28.0;
const MIN_DOT_SPACING: f32 = 16.0;
const MAX_DOTS: i64 = 12_000;
const DOT_SIZE: f32 = 1.25;

/// Paints a subtle DataGrip-style dot grid across `bounds`.
///
/// The world grid scales with the viewport zoom. When zoomed far out the world spacing is
/// widened so the screen-space grid never becomes noisy or expensive to paint.
pub fn paint_dot_grid(
    bounds: Bounds<Pixels>,
    viewport: &Viewport,
    dot_color: Hsla,
    window: &mut Window,
) {
    let view_w = bounds.size.width.as_f32();
    let view_h = bounds.size.height.as_f32();
    if !view_w.is_finite() || !view_h.is_finite() || view_w <= 0.0 || view_h <= 0.0 {
        return;
    }
    let zoom = if viewport.zoom.is_finite() && viewport.zoom > 0.0 {
        viewport.zoom
    } else {
        1.0
    };
    let pan_x = if viewport.pan_x.is_finite() {
        viewport.pan_x
    } else {
        0.0
    };
    let pan_y = if viewport.pan_y.is_finite() {
        viewport.pan_y
    } else {
        0.0
    };

    let mut world_spacing = BASE_DOT_SPACING;
    let mut screen_spacing = world_spacing * zoom;
    let mut widened = 0;
    while screen_spacing < MIN_DOT_SPACING && widened < 12 {
        world_spacing *= 2.0;
        screen_spacing *= 2.0;
        widened += 1;
    }
    if screen_spacing < MIN_DOT_SPACING {
        return;
    }

    let world_min_x = (0.0 - pan_x) / zoom;
    let world_max_x = (view_w - pan_x) / zoom;
    let world_min_y = (0.0 - pan_y) / zoom;
    let world_max_y = (view_h - pan_y) / zoom;
    if ![world_min_x, world_max_x, world_min_y, world_max_y]
        .into_iter()
        .all(f32::is_finite)
    {
        return;
    }

    let start_x = (world_min_x / world_spacing).floor().clamp(-1e9, 1e9) as i64;
    let end_x = (world_max_x / world_spacing).ceil().clamp(-1e9, 1e9) as i64;
    let start_y = (world_min_y / world_spacing).floor().clamp(-1e9, 1e9) as i64;
    let end_y = (world_max_y / world_spacing).ceil().clamp(-1e9, 1e9) as i64;
    let count_x = end_x.saturating_sub(start_x).saturating_add(1);
    let count_y = end_y.saturating_sub(start_y).saturating_add(1);
    if count_x <= 0 || count_y <= 0 || count_x.saturating_mul(count_y) > MAX_DOTS {
        return;
    }

    let dot_size = px(DOT_SIZE);
    let half = px(DOT_SIZE * 0.5);
    let min_x = bounds.origin.x - px(1.0);
    let max_x = bounds.origin.x + bounds.size.width + px(1.0);
    let min_y = bounds.origin.y - px(1.0);
    let max_y = bounds.origin.y + bounds.size.height + px(1.0);

    for grid_x in start_x..=end_x {
        let screen_x = grid_x as f32 * world_spacing * zoom + pan_x;
        let x = bounds.origin.x + px(screen_x);
        if x < min_x || x > max_x {
            continue;
        }
        for grid_y in start_y..=end_y {
            let screen_y = grid_y as f32 * world_spacing * zoom + pan_y;
            let y = bounds.origin.y + px(screen_y);
            if y < min_y || y > max_y {
                continue;
            }
            window.paint_quad(
                fill(
                    Bounds::new(point(x - half, y - half), size(dot_size, dot_size)),
                    dot_color,
                )
                .corner_radii(half),
            );
        }
    }
}

/// Paints a smooth horizontal cubic Bézier edge from `from` to `to`, optionally ending with a
/// filled arrowhead whose tip touches `to`.
///
/// Points are in window-space pixels. The curve bows horizontally along the dominant x
/// direction, matching right-to-left or left-to-right data-flow diagrams.
pub fn paint_cubic_edge(
    from: Point<Pixels>,
    to: Point<Pixels>,
    width: f32,
    color: Hsla,
    arrow_head_at_to: bool,
    window: &mut Window,
) {
    if ![
        from.x.as_f32(),
        from.y.as_f32(),
        to.x.as_f32(),
        to.y.as_f32(),
    ]
    .into_iter()
    .all(f32::is_finite)
    {
        return;
    }
    let width = if width.is_finite() {
        width.max(0.5)
    } else {
        1.0
    };
    let dx = to.x - from.x;
    let dir_x = if dx >= px(0.0) { 1.0 } else { -1.0 };
    let reach = (dx.abs().as_f32() * 0.5).clamp(18.0, 140.0);
    let control_a = point(from.x + px(dir_x * reach), from.y);
    let control_b = point(to.x - px(dir_x * reach), to.y);

    let mut builder = PathBuilder::stroke(px(width));
    builder.move_to(from);
    builder.cubic_bezier_to(to, control_a, control_b);
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }

    if arrow_head_at_to {
        paint_arrow_head(to, dir_x, width, color, window);
    }
}

fn paint_arrow_head(tip: Point<Pixels>, dir_x: f32, width: f32, color: Hsla, window: &mut Window) {
    let length = (7.5 + width * 0.9).clamp(7.5, 14.0);
    let half_height = (length * 0.48).max(3.5);
    let base_x = tip.x - px(dir_x * length);
    let mut builder = PathBuilder::fill();
    builder.move_to(tip);
    builder.line_to(point(base_x, tip.y - px(half_height)));
    builder.line_to(point(base_x, tip.y + px(half_height)));
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

/// Paints an orthogonal (axis-aligned) polyline connector through `points`.
pub fn paint_orthogonal_edge(
    points: &[Point<Pixels>],
    width: f32,
    color: Hsla,
    window: &mut Window,
) {
    let Some((first, rest)) = points.split_first() else {
        return;
    };
    if rest.is_empty() {
        return;
    }
    let width = if width.is_finite() {
        width.max(0.5)
    } else {
        1.0
    };
    let mut builder = PathBuilder::stroke(px(width));
    builder.move_to(*first);
    for point in rest {
        builder.line_to(*point);
    }
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

/// Paints a crow's-foot "many" cardinality marker where a connector meets an entity edge.
///
/// `attach` is the point on the entity edge and `away` is another point along the connector in
/// the direction away from the entity. The three prongs fan out toward `attach`.
pub fn paint_crows_foot(
    attach: Point<Pixels>,
    away: Point<Pixels>,
    size: f32,
    width: f32,
    color: Hsla,
    window: &mut Window,
) {
    if ![
        attach.x.as_f32(),
        attach.y.as_f32(),
        away.x.as_f32(),
        away.y.as_f32(),
    ]
    .into_iter()
    .all(f32::is_finite)
    {
        return;
    }
    let size = if size.is_finite() && size > 0.0 {
        size
    } else {
        8.0
    };
    let width = if width.is_finite() {
        width.max(0.5)
    } else {
        1.0
    };
    let (ux, uy) = unit_direction(attach, away);
    let junction = point(attach.x + px(ux * size), attach.y + px(uy * size));
    let perp_x = -uy;
    let perp_y = ux;
    let spread = size * 0.65;
    let left = point(
        attach.x + px(perp_x * spread),
        attach.y + px(perp_y * spread),
    );
    let right = point(
        attach.x - px(perp_x * spread),
        attach.y - px(perp_y * spread),
    );

    let mut builder = PathBuilder::stroke(px(width));
    for target in [left, attach, right] {
        builder.move_to(junction);
        builder.line_to(target);
    }
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

/// Paints a "one" cardinality bar centered at `center`, perpendicular to the connector
/// direction defined by the vector from `center` toward `along`.
pub fn paint_single_bar(
    center: Point<Pixels>,
    along: Point<Pixels>,
    length: f32,
    width: f32,
    color: Hsla,
    window: &mut Window,
) {
    if ![
        center.x.as_f32(),
        center.y.as_f32(),
        along.x.as_f32(),
        along.y.as_f32(),
    ]
    .into_iter()
    .all(f32::is_finite)
    {
        return;
    }
    let length = if length.is_finite() && length > 0.0 {
        length
    } else {
        12.0
    };
    let width = if width.is_finite() {
        width.max(0.5)
    } else {
        1.0
    };
    let (ux, uy) = unit_direction(center, along);
    let perp_x = -uy;
    let perp_y = ux;
    let half = length * 0.5;
    let start = point(center.x - px(perp_x * half), center.y - px(perp_y * half));
    let end = point(center.x + px(perp_x * half), center.y + px(perp_y * half));

    let mut builder = PathBuilder::stroke(px(width));
    builder.move_to(start);
    builder.line_to(end);
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn unit_direction(from: Point<Pixels>, to: Point<Pixels>) -> (f32, f32) {
    let dx = (to.x - from.x).as_f32();
    let dy = (to.y - from.y).as_f32();
    let length = (dx * dx + dy * dy).sqrt();
    if length.is_finite() && length > 0.0001 {
        (dx / length, dy / length)
    } else {
        (1.0, 0.0)
    }
}
