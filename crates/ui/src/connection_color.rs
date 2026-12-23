//! Per-connection accent color palette and shared UI elements.
//!
//! Connection colors are independent of the deployment environment: a production connection
//! keeps its danger border and warnings, while its optional user-chosen color tints the
//! explorer row, the panel toolbar and the dock tab swatch.

use gpui_kit::*;
use kestrel_core::ConnectionColor;

/// Opacity of the subtle panel/row background tint in dark mode.
const TINT_ALPHA_DARK: f32 = 0.11;
/// Opacity of the subtle panel/row background tint in light mode.
const TINT_ALPHA_LIGHT: f32 = 0.08;
/// Opacity of the panel toolbar tint in dark mode.
const TOOLBAR_TINT_ALPHA_DARK: f32 = 0.14;
/// Opacity of the panel toolbar tint in light mode.
const TOOLBAR_TINT_ALPHA_LIGHT: f32 = 0.10;

/// The accent color of one connection color in the active light/dark mode.
///
/// The palette is tuned to read as a clear, high-craft accent on both Kestrel's soft dark
/// background and the light theme without becoming neon.
pub fn accent(color: ConnectionColor, is_dark: bool) -> Hsla {
    let (h, s, l) = match (color, is_dark) {
        // Dark mode: luminous accents that stay legible against #1b1e26.
        (ConnectionColor::Rose, true) => (0.965, 0.80, 0.66),
        (ConnectionColor::Amber, true) => (0.105, 0.88, 0.61),
        (ConnectionColor::Emerald, true) => (0.415, 0.62, 0.51),
        (ConnectionColor::Sky, true) => (0.555, 0.82, 0.62),
        (ConnectionColor::Violet, true) => (0.745, 0.75, 0.69),
        (ConnectionColor::Orange, true) => (0.065, 0.88, 0.62),
        (ConnectionColor::Teal, true) => (0.480, 0.66, 0.48),
        // Light mode: the same hue families, deepened for contrast on light surfaces.
        (ConnectionColor::Rose, false) => (0.965, 0.70, 0.50),
        (ConnectionColor::Amber, false) => (0.100, 0.82, 0.42),
        (ConnectionColor::Emerald, false) => (0.415, 0.62, 0.38),
        (ConnectionColor::Sky, false) => (0.555, 0.76, 0.45),
        (ConnectionColor::Violet, false) => (0.745, 0.66, 0.54),
        (ConnectionColor::Orange, false) => (0.065, 0.82, 0.49),
        (ConnectionColor::Teal, false) => (0.480, 0.68, 0.36),
    };
    hsla(h, s, l, 1.0)
}

/// Subtle background tint for an explorer row or panel surface.
pub fn tint(color: ConnectionColor, is_dark: bool) -> Hsla {
    let alpha = if is_dark {
        TINT_ALPHA_DARK
    } else {
        TINT_ALPHA_LIGHT
    };
    accent(color, is_dark).opacity(alpha)
}

/// Subtle tint for a panel toolbar when the connection has a color.
pub fn toolbar_tint(color: ConnectionColor, is_dark: bool) -> Hsla {
    let alpha = if is_dark {
        TOOLBAR_TINT_ALPHA_DARK
    } else {
        TOOLBAR_TINT_ALPHA_LIGHT
    };
    accent(color, is_dark).opacity(alpha)
}

/// Small rounded-square swatch (distinct from round environment/status dots).
pub fn swatch(color: ConnectionColor, is_dark: bool) -> Div {
    div()
        .size(px(8.))
        .flex_shrink_0()
        .rounded(px(2.))
        .bg(accent(color, is_dark))
}

/// Crisp 2px full-width accent bar rendered above a panel toolbar.
pub fn accent_bar(color: Option<ConnectionColor>, is_dark: bool) -> Option<Div> {
    color.map(|color| {
        div()
            .w_full()
            .h(px(2.))
            .flex_shrink_0()
            .bg(accent(color, is_dark))
    })
}

#[cfg(test)]
mod tests {
    use gpui_kit::Hsla;
    use kestrel_core::ConnectionColor;

    use super::{accent, accent_bar, tint, toolbar_tint};

    fn assert_valid_hsla(color: Hsla, label: &str) {
        assert!(color.h.is_finite(), "{label}: hue must be finite");
        assert!(color.s.is_finite(), "{label}: saturation must be finite");
        assert!(color.l.is_finite(), "{label}: lightness must be finite");
        assert!(color.a.is_finite(), "{label}: alpha must be finite");
        assert!(
            (0.0..=1.0).contains(&color.h),
            "{label}: hue out of range: {}",
            color.h
        );
        assert!(
            (0.0..=1.0).contains(&color.s),
            "{label}: saturation out of range: {}",
            color.s
        );
        assert!(
            (0.0..=1.0).contains(&color.l),
            "{label}: lightness out of range: {}",
            color.l
        );
        assert!(
            (0.0..=1.0).contains(&color.a),
            "{label}: alpha out of range: {}",
            color.a
        );
    }

    #[test]
    fn every_variant_produces_valid_colors_in_light_and_dark() {
        for color in ConnectionColor::ALL.iter().copied() {
            for is_dark in [false, true] {
                let accent = accent(color, is_dark);
                assert_valid_hsla(accent, &format!("accent {color:?} dark={is_dark}"));
                assert_eq!(accent.a, 1.0, "accent swatches are opaque");

                let tint = tint(color, is_dark);
                let toolbar = toolbar_tint(color, is_dark);
                assert_valid_hsla(tint, &format!("tint {color:?} dark={is_dark}"));
                assert_valid_hsla(toolbar, &format!("toolbar {color:?} dark={is_dark}"));
                assert_eq!(tint.h, accent.h);
                assert_eq!(tint.s, accent.s);
                assert_eq!(tint.l, accent.l);
                assert!((tint.a - if is_dark { 0.11 } else { 0.08 }).abs() < 1e-4);
                assert!((toolbar.a - if is_dark { 0.14 } else { 0.10 }).abs() < 1e-4);
            }
        }
    }

    #[test]
    fn palette_entries_are_distinct_within_each_mode() {
        for is_dark in [false, true] {
            for (index, left) in ConnectionColor::ALL.iter().copied().enumerate() {
                for right in ConnectionColor::ALL.iter().copied().skip(index + 1) {
                    assert_ne!(
                        accent(left, is_dark),
                        accent(right, is_dark),
                        "{left:?} and {right:?} must be distinguishable (dark={is_dark})"
                    );
                }
            }
        }
    }

    #[test]
    fn accent_bar_follows_the_presence_of_a_color() {
        assert!(accent_bar(None, true).is_none());
        assert!(accent_bar(Some(ConnectionColor::Teal), true).is_some());
    }
}
