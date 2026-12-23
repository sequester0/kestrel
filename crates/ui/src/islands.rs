//! JetBrains Islands chrome: rounded surfaces floating on a common canvas.
//!
//! An island is a rounded panel with a 1px outline and a canvas-colored corner
//! mask that clips the square content box into the rounded shape. Gutters between
//! islands are the shared canvas color so panels read as separate surfaces.

use std::rc::Rc;

use gpui_kit::base::{ResizeHandleContext, ResizeHandleRenderer, ResizeHandleState};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::*;
use gpui_kit::*;

/// Width of the canvas gutter between neighbouring islands.
pub const GAP: Pixels = px(6.);

/// Half the gutter, applied on the side of each island facing a split.
pub const HALF_GAP: Pixels = px(3.);

/// Corner radius of top-level islands.
pub const RADIUS: Pixels = px(10.);

/// Corner radius of islands nested inside another surface.
pub const INNER_RADIUS: Pixels = px(8.);

/// Width of the corner mask border. Covers the square corner overflow of a
/// rounded rectangle: `RADIUS * (sqrt(2) - 1) < MASK < GAP`.
const MASK: Pixels = px(5.);

/// The shared canvas color behind every island.
pub fn canvas(cx: &App) -> Hsla {
    cx.theme().title_bar
}

/// Builds one rounded island surface with outline and canvas corner mask.
pub fn island(selector: &'static str, radius: Pixels, content: impl IntoElement, cx: &App) -> Div {
    let theme = cx.theme();
    let background = theme.background;
    let window_border = theme.window_border;
    let canvas = canvas(cx);

    div()
        .debug_selector(move || selector.to_string())
        .relative()
        .size_full()
        .min_w_0()
        .min_h_0()
        .child(
            div()
                .size_full()
                .p(px(1.))
                .overflow_hidden()
                .rounded(radius)
                .bg(background)
                .child(content),
        )
        .child(
            div()
                .absolute()
                .inset(-MASK)
                .border(MASK)
                .border_color(canvas)
                .rounded(radius + MASK),
        )
        .child(
            div()
                .absolute()
                .inset_0()
                .border_1()
                .border_color(window_border)
                .rounded(radius),
        )
}

/// The island gutter handle: an invisible resting gutter that reveals a centered
/// rounded pill on hover and grows while pressed or dragged.
pub fn gutter_handle() -> ResizeHandleRenderer {
    Rc::new(
        |handle: &ResizeHandleContext, _window: &mut Window, cx: &mut App| {
            let (length, alpha) = match handle.state() {
                ResizeHandleState::Idle => (px(0.), 0.),
                ResizeHandleState::Hovered => (px(28.), 0.45),
                ResizeHandleState::Pressed => (px(36.), 0.7),
                ResizeHandleState::Dragging => (px(48.), 0.9),
            };
            let color = cx.theme().muted_foreground.opacity(alpha);
            let axis = handle.axis();
            let pill = div()
                .flex_none()
                .rounded(px(3.))
                .bg(color)
                .map(|pill| match axis {
                    Axis::Horizontal => pill.w(px(3.)).h(length).ml((px(3.) - px(1.)) * -0.5),
                    Axis::Vertical => pill.h(px(3.)).w(length).mt((px(3.) - px(1.)) * -0.5),
                });
            let slot = div()
                .flex_none()
                .flex()
                .map(|slot| match axis {
                    Axis::Horizontal => slot.w(px(1.)).h_full().items_center(),
                    Axis::Vertical => slot.h(px(1.)).w_full().items_start().justify_center(),
                })
                .child(pill);
            Some(slot.into_any_element())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::{GAP, MASK, RADIUS};

    #[test]
    fn mask_covers_the_rounded_corner_without_entering_the_gutter() {
        assert!(MASK < GAP);
        assert!(RADIUS * (2f32.sqrt() - 1.) < MASK);
    }
}
