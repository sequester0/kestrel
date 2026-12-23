//! Shared GPUI graph viewport and painting utilities.
//!
//! The viewport math is pure and unit-testable. The painting helpers draw inside a GPUI
//! [`canvas`](gpui_kit::canvas) paint callback and are shared by the execution plan graph and
//! future diagram views such as the ER diagram.

pub mod er_layout;
pub mod paint;
pub mod viewport;

pub use er_layout::{
    ER_CARD_W, ER_COLLAPSED_COLS, ER_HEADER_H, ER_ROW_H, card_height, layout_er_diagram,
};
pub use paint::{
    paint_crows_foot, paint_cubic_edge, paint_dot_grid, paint_orthogonal_edge, paint_single_bar,
};
pub use viewport::Viewport;
