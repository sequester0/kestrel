//! Small GPUI animation helpers shared by the UI views.
//!
//! Repeating animations must only be mounted while the state they describe is actually live
//! (`Running`/`Connecting`); a frame budget is wasted for every repeating animation left on screen.
//! One-shot animations are keyed by a sequence number so bumping the number replays them.

use std::time::Duration;

use gpui_kit::*;

/// Fades `el` in over 160 ms.
pub fn fade_in(id: impl Into<ElementId>, el: Div) -> AnimationElement<Div> {
    el.with_animation(
        id,
        Animation::new(Duration::from_millis(160)).with_easing(ease_out_quint()),
        |el, t| el.opacity(t),
    )
}

/// Fades `el` in while sliding it up from 6 px below its resting position.
pub fn fade_slide_in(id: impl Into<ElementId>, el: Div) -> AnimationElement<Div> {
    el.with_animation(
        id,
        Animation::new(Duration::from_millis(200)).with_easing(ease_out_quint()),
        |el, t| el.relative().opacity(t).top(px(6. * (1. - t))),
    )
}

/// A pulsing 8 px dot, used for live "running"/"connecting" indicators.
///
/// Callers must only render this while the underlying operation is active.
pub fn pulse_dot(id: impl Into<ElementId>, color: Hsla) -> AnimationElement<Div> {
    div()
        .size(px(8.))
        .rounded_full()
        .flex_shrink_0()
        .bg(color)
        .with_animation(
            id,
            Animation::new(Duration::from_millis(1200))
                .repeat()
                .with_easing(pulsating_between(0.35, 1.0))
                .with_max_fps(60.),
            |el, t| el.opacity(t),
        )
}

/// A static 8 px status dot.
pub fn status_dot(color: Hsla) -> Div {
    div().size(px(8.)).rounded_full().flex_shrink_0().bg(color)
}
