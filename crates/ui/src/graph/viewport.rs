//! Pure pan/zoom viewport math for graph views.

/// Smallest allowed zoom factor.
pub const MIN_ZOOM: f32 = 0.2;

/// Largest allowed interactive zoom factor.
pub const MAX_ZOOM: f32 = 2.0;

/// Largest zoom factor produced by [`Viewport::fit`] so tiny graphs do not blow up.
pub const FIT_MAX_ZOOM: f32 = 1.25;

/// Screen-space pan and zoom transform for a world-space graph canvas.
///
/// A world point maps to screen space as `world * zoom + pan`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    /// Horizontal screen-space pan in pixels.
    pub pan_x: f32,
    /// Vertical screen-space pan in pixels.
    pub pan_y: f32,
    /// Scale factor, clamped to [`MIN_ZOOM`]..=[`MAX_ZOOM`] by viewport operations.
    pub zoom: f32,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            pan_x: 0.0,
            pan_y: 0.0,
            zoom: 1.0,
        }
    }
}

impl Viewport {
    /// Creates a viewport with zero pan and unit zoom.
    pub fn new() -> Self {
        Self::default()
    }

    fn sanitized_zoom(&self) -> f32 {
        if self.zoom.is_finite() {
            self.zoom.clamp(MIN_ZOOM, MAX_ZOOM)
        } else {
            1.0
        }
    }

    fn sanitized_pan_x(&self) -> f32 {
        if self.pan_x.is_finite() {
            self.pan_x
        } else {
            0.0
        }
    }

    fn sanitized_pan_y(&self) -> f32 {
        if self.pan_y.is_finite() {
            self.pan_y
        } else {
            0.0
        }
    }

    /// Converts a world-space point to screen-space pixels.
    pub fn to_screen(&self, wx: f32, wy: f32) -> (f32, f32) {
        let zoom = self.sanitized_zoom();
        (
            wx * zoom + self.sanitized_pan_x(),
            wy * zoom + self.sanitized_pan_y(),
        )
    }

    /// Converts a screen-space point back to world space.
    pub fn to_world(&self, sx: f32, sy: f32) -> (f32, f32) {
        let zoom = self.sanitized_zoom();
        (
            (sx - self.sanitized_pan_x()) / zoom,
            (sy - self.sanitized_pan_y()) / zoom,
        )
    }

    /// Zooms by `factor` while keeping the world point under the cursor stationary.
    pub fn zoom_at(&mut self, cursor_x: f32, cursor_y: f32, factor: f32) {
        if !cursor_x.is_finite() || !cursor_y.is_finite() || !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let old_zoom = self.sanitized_zoom();
        let old_pan_x = self.sanitized_pan_x();
        let old_pan_y = self.sanitized_pan_y();
        let world_x = (cursor_x - old_pan_x) / old_zoom;
        let world_y = (cursor_y - old_pan_y) / old_zoom;
        let new_zoom = (old_zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.zoom = new_zoom;
        self.pan_x = cursor_x - world_x * new_zoom;
        self.pan_y = cursor_y - world_y * new_zoom;
    }

    /// Centers and scales `content` bounds inside a viewport with `padding` on each side.
    ///
    /// The fitted zoom is clamped to [`MIN_ZOOM`]..=[`FIT_MAX_ZOOM`] so tiny plans do not blow
    /// up awkwardly and very large plans remain within the interactive zoom range.
    #[allow(clippy::too_many_arguments)]
    pub fn fit(
        &mut self,
        content_min_x: f32,
        content_min_y: f32,
        content_max_x: f32,
        content_max_y: f32,
        view_w: f32,
        view_h: f32,
        padding: f32,
    ) {
        if ![content_min_x, content_min_y, content_max_x, content_max_y]
            .into_iter()
            .all(f32::is_finite)
        {
            return;
        }
        let content_w = (content_max_x - content_min_x).max(0.0);
        let content_h = (content_max_y - content_min_y).max(0.0);
        let padding = if padding.is_finite() && padding >= 0.0 {
            padding
        } else {
            0.0
        };
        let view_w = if view_w.is_finite() && view_w > 0.0 {
            view_w
        } else {
            1.0
        };
        let view_h = if view_h.is_finite() && view_h > 0.0 {
            view_h
        } else {
            1.0
        };
        let available_w = (view_w - padding * 2.0).max(1.0);
        let available_h = (view_h - padding * 2.0).max(1.0);
        let zoom = match (content_w > 0.0, content_h > 0.0) {
            (true, true) => (available_w / content_w)
                .min(available_h / content_h)
                .clamp(MIN_ZOOM, FIT_MAX_ZOOM),
            (true, false) => (available_w / content_w).clamp(MIN_ZOOM, FIT_MAX_ZOOM),
            (false, true) => (available_h / content_h).clamp(MIN_ZOOM, FIT_MAX_ZOOM),
            (false, false) => 1.0,
        };
        let center_x = (content_min_x + content_max_x) * 0.5;
        let center_y = (content_min_y + content_max_y) * 0.5;
        self.zoom = zoom;
        self.pan_x = view_w * 0.5 - center_x * zoom;
        self.pan_y = view_h * 0.5 - center_y * zoom;
    }

    /// Centers the world point `(world_x, world_y)` in a viewport of `view_w` by `view_h`.
    pub fn center_on(&mut self, world_x: f32, world_y: f32, view_w: f32, view_h: f32) {
        if !world_x.is_finite() || !world_y.is_finite() {
            return;
        }
        let zoom = self.sanitized_zoom();
        let view_w = if view_w.is_finite() { view_w } else { 0.0 };
        let view_h = if view_h.is_finite() { view_h } else { 0.0 };
        self.zoom = zoom;
        self.pan_x = view_w * 0.5 - world_x * zoom;
        self.pan_y = view_h * 0.5 - world_y * zoom;
    }
}

#[cfg(test)]
mod tests {
    use super::{FIT_MAX_ZOOM, MAX_ZOOM, MIN_ZOOM, Viewport};

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-4,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn default_and_screen_world_round_trip() {
        let default = Viewport::default();
        assert_eq!(default.pan_x, 0.0);
        assert_eq!(default.pan_y, 0.0);
        assert_eq!(default.zoom, 1.0);

        let viewport = Viewport {
            pan_x: 42.5,
            pan_y: -17.25,
            zoom: 1.75,
        };
        let (sx, sy) = viewport.to_screen(120.0, -40.0);
        assert_close(sx, 120.0 * 1.75 + 42.5);
        assert_close(sy, -40.0 * 1.75 - 17.25);
        let (wx, wy) = viewport.to_world(sx, sy);
        assert_close(wx, 120.0);
        assert_close(wy, -40.0);
    }

    #[test]
    fn zoom_at_keeps_cursor_anchor_world_point_fixed() {
        let mut viewport = Viewport {
            pan_x: 30.0,
            pan_y: -12.0,
            zoom: 1.0,
        };
        let cursor = (240.0_f32, 160.0_f32);
        let anchor_before = viewport.to_world(cursor.0, cursor.1);
        viewport.zoom_at(cursor.0, cursor.1, 1.5);
        assert_close(viewport.zoom, 1.5);
        let anchor_after = viewport.to_world(cursor.0, cursor.1);
        assert_close(anchor_after.0, anchor_before.0);
        assert_close(anchor_after.1, anchor_before.1);
        let screen_after = viewport.to_screen(anchor_before.0, anchor_before.1);
        assert_close(screen_after.0, cursor.0);
        assert_close(screen_after.1, cursor.1);

        // Zoom clamps and remains anchored to the same cursor point.
        viewport.zoom_at(cursor.0, cursor.1, 100.0);
        assert_close(viewport.zoom, MAX_ZOOM);
        let anchor_clamped = viewport.to_world(cursor.0, cursor.1);
        assert_close(anchor_clamped.0, anchor_before.0);
        assert_close(anchor_clamped.1, anchor_before.1);

        viewport.zoom_at(cursor.0, cursor.1, 0.0001);
        assert_close(viewport.zoom, MIN_ZOOM);
        let anchor_min = viewport.to_world(cursor.0, cursor.1);
        assert_close(anchor_min.0, anchor_before.0);
        assert_close(anchor_min.1, anchor_before.1);
    }

    #[test]
    fn fit_centers_content_and_clamps_zoom() {
        let mut viewport = Viewport::default();
        viewport.fit(100.0, 50.0, 500.0, 250.0, 1000.0, 600.0, 20.0);
        // Fits inside 960x560 -> min(2.4, 2.8) = 2.4, clamped to 1.25.
        assert_close(viewport.zoom, FIT_MAX_ZOOM);
        let (sx, sy) = viewport.to_screen(300.0, 150.0);
        assert_close(sx, 500.0);
        assert_close(sy, 300.0);

        // Large content scales down but never below MIN_ZOOM.
        viewport.fit(0.0, 0.0, 10_000.0, 10_000.0, 800.0, 600.0, 0.0);
        assert_close(viewport.zoom, MIN_ZOOM);
        let (sx, sy) = viewport.to_screen(5_000.0, 5_000.0);
        assert_close(sx, 400.0);
        assert_close(sy, 300.0);

        // Moderate content uses exact fit zoom and stays centered.
        viewport.fit(0.0, 0.0, 800.0, 400.0, 1000.0, 600.0, 0.0);
        assert_close(viewport.zoom, 1.25);
        let (sx, sy) = viewport.to_screen(400.0, 200.0);
        assert_close(sx, 500.0);
        assert_close(sy, 300.0);
    }

    #[test]
    fn center_on_keeps_zoom_and_centers_world_point() {
        let mut viewport = Viewport {
            pan_x: 0.0,
            pan_y: 0.0,
            zoom: 1.5,
        };
        viewport.center_on(200.0, 120.0, 900.0, 700.0);
        assert_close(viewport.zoom, 1.5);
        let (sx, sy) = viewport.to_screen(200.0, 120.0);
        assert_close(sx, 450.0);
        assert_close(sy, 350.0);
    }
}
