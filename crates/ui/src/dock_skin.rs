//! DataGrip-style dock skin layered over `gpui_kit`'s [`DockSkin`].
//!
//! The component skin hides the tab bar whenever a group shows a single panel, which hides a
//! console's icon, title and close button. This skin keeps the tab bar for one panel as well,
//! closes tabs through a host-provided callback so closing the last tab of a connection is
//! allowed, and renders each tab with the panel's own title element.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::base::{LogicalStyledExt as _, ResizeHandleContext};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{
    BasePanelView, DockArea, DockAreaRenderer, DockContext, DockPlacement, DockSkin, DragPanel,
    DropIndicator, NodeId, PanelHandle, PanelId, PanelState, TabGroupContext, TabGroupRenderer,
};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme as _, IconName, Selectable as _, Sizable as _, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

/// Callback invoked when a tab's close button or middle-click asks to close a panel.
pub type CloseTab = Rc<dyn Fn(PanelId, &mut Window, &mut App)>;

/// Size reported to the dock for the tab drag preview, so the drop placeholder flies from the
/// same bounds the preview occupies.
const DRAG_PREVIEW_SIZE: Size<Pixels> = size(px(120.), px(30.));

/// Skin wrapping the stock component skin with Kestrel's tab bar presentation.
pub struct KestrelDockSkin {
    inner: Rc<DockSkin>,
    on_close: CloseTab,
}

struct KestrelTabGroup {
    inner: Rc<dyn TabGroupRenderer>,
    on_close: CloseTab,
    scroll: ScrollHandle,
    last_active: Rc<Cell<Option<usize>>>,
}

/// Builds a dock area wearing [`KestrelDockSkin`].
pub fn dock_area(
    id: impl Into<SharedString>,
    version: Option<usize>,
    on_close: CloseTab,
    window: &mut Window,
    cx: &mut App,
) -> Entity<DockArea> {
    cx.new(|cx| {
        let inner = DockSkin::new(cx);
        DockArea::new(id, version, window, cx)
            .with_renderer(Rc::new(KestrelDockSkin { inner, on_close }))
    })
}

impl DockAreaRenderer for KestrelDockSkin {
    fn closed_dock_extent(&self, placement: DockPlacement) -> Pixels {
        self.inner.closed_dock_extent(placement)
    }

    fn frame(&self, window: &mut Window, cx: &mut App) -> Stateful<Div> {
        self.inner.frame(window, cx)
    }

    fn split_frame(
        &self,
        node: NodeId,
        axis: Axis,
        window: &mut Window,
        cx: &mut App,
    ) -> Stateful<Div> {
        self.inner.split_frame(node, axis, window, cx)
    }

    fn center_frame(&self, window: &mut Window, cx: &mut App) -> Stateful<Div> {
        self.inner.center_frame(window, cx)
    }

    fn render_split_handle(
        &self,
        handle: &ResizeHandleContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        self.inner.render_split_handle(handle, window, cx)
    }

    fn render_dock(
        &self,
        dock: &DockContext,
        content: AnyElement,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        self.inner.render_dock(dock, content, window, cx)
    }

    fn build_placeholder(
        &self,
        state: &PanelState,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Arc<dyn BasePanelView>> {
        self.inner.build_placeholder(state, window, cx)
    }

    fn tab_group_renderer(&self) -> Rc<dyn TabGroupRenderer> {
        Rc::new(KestrelTabGroup {
            inner: self.inner.tab_group_renderer(),
            on_close: self.on_close.clone(),
            scroll: ScrollHandle::new(),
            last_active: Rc::new(Cell::new(None)),
        })
    }
}

/// Small preview following the pointer while a tab is dragged.
struct DragTabPreview {
    name: SharedString,
}

impl Render for DragTabPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("drag-tab-preview")
            .cursor_grab()
            .py_1()
            .px_3()
            .w_24()
            .overflow_hidden()
            .whitespace_nowrap()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .text_color(cx.theme().tab_foreground)
            .bg(cx.theme().tokens.tab_active)
            .opacity(0.75)
            .child(self.name.clone())
    }
}

impl TabGroupRenderer for KestrelTabGroup {
    fn frame(&self, group: &TabGroupContext, window: &mut Window, cx: &mut App) -> Stateful<Div> {
        self.inner.frame(group, window, cx)
    }

    fn content_frame(
        &self,
        group: &TabGroupContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Stateful<Div> {
        self.inner.content_frame(group, window, cx)
    }

    fn render_tab_bar(
        &self,
        group: &TabGroupContext,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let visible: Vec<usize> = group
            .panels()
            .iter()
            .enumerate()
            .filter(|(_, panel)| panel.visible(cx))
            .map(|(ix, _)| ix)
            .collect();
        if visible.is_empty() {
            return Empty.into_any_element();
        }

        let collapsed = group.is_collapsed();
        let droppable = group.is_droppable();
        let tabs_count = group.panels().len();
        let active_ix = group.active_ix();
        let active_id = group.active_panel().map(|panel| panel.panel_id(cx));

        if self.last_active.replace(Some(active_ix)) != Some(active_ix)
            && let Some(visible_ix) = visible.iter().position(|ix| *ix == active_ix)
        {
            self.scroll.scroll_to_item(visible_ix);
        }

        let tabs: Vec<Tab> = visible
            .into_iter()
            .map(|ix| {
                let panel = &group.panels()[ix];
                let panel_id = panel.panel_id(cx);
                let handle = PanelHandle::of(panel);
                let title_style = handle.and_then(|handle| handle.title_style(cx));
                let tab_name = handle
                    .and_then(|handle| handle.tab_name(cx))
                    .unwrap_or_else(|| SharedString::from(panel.panel_name(cx)));
                let content = match handle {
                    Some(handle) => handle.title(window, cx),
                    None => SharedString::from(panel.panel_name(cx)).into_any_element(),
                };
                let can_close = panel.closable(cx) && !collapsed;
                let drag = (!collapsed && group.is_draggable())
                    .then(|| group.drag_panel(ix, cx))
                    .flatten();

                let mut tab = Tab::new()
                    .aria_label(tab_name.clone())
                    .child(
                        div()
                            .max_w(px(220.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .when_some(title_style, |this, style| {
                                this.bg(style.background).text_color(style.foreground)
                            })
                            .child(content),
                    )
                    .selected(!collapsed && active_id == Some(panel_id))
                    .on_click({
                        let group = group.clone();
                        let last_active = self.last_active.clone();
                        move |_, window, cx| {
                            last_active.set(Some(ix));
                            group.select_tab(ix, window, cx);
                        }
                    });

                if can_close {
                    let on_close = self.on_close.clone();
                    let suffix_close = on_close.clone();
                    tab = tab
                        .suffix(
                            Button::new(("close-tab", ix))
                                .icon(IconName::Close)
                                .xsmall()
                                .ghost()
                                .tab_stop(false)
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    (suffix_close)(panel_id, window, cx);
                                }),
                        )
                        .on_aux_click(move |event, window, cx| {
                            if event.is_middle_click() {
                                (on_close)(panel_id, window, cx);
                            }
                        });
                }

                if let Some(drag) = drag {
                    let drag_name = tab_name.clone();
                    tab = tab.on_drag(drag, move |drag, offset, _, cx| {
                        cx.stop_propagation();
                        drag.set_drag_offset(offset);
                        drag.set_preview_size(DRAG_PREVIEW_SIZE);
                        cx.new(|_| DragTabPreview {
                            name: drag_name.clone(),
                        })
                    });
                }

                if !collapsed && droppable {
                    let group_for_over = group.clone();
                    let group_for_drop = group.clone();
                    tab = tab
                        .drag_over::<DragPanel>(move |this, drag, _, cx| {
                            let dragged_ix = group_for_over
                                .panels()
                                .iter()
                                .position(|panel| panel.panel_id(cx) == drag.panel());
                            let this = if dragged_ix.is_some_and(|drag_ix| drag_ix < ix) {
                                this.border_e(px(2.), cx)
                            } else {
                                this.border_s(px(2.), cx)
                            };
                            this.border_color(cx.theme().drag_border)
                        })
                        .on_drop(move |drag: &DragPanel, window, cx| {
                            group_for_drop.drop_panel(drag.clone(), Some(ix), true, window, cx);
                        });
                }

                tab
            })
            .collect();

        let zoomed = group.is_zoomed();
        TabBar::new("tab-bar")
            .track_scroll(&self.scroll)
            .children(tabs)
            .last_empty_space(
                // Empty space so a panel can be moved past the last tab.
                div()
                    .id("tab-bar-empty-space")
                    .h_full()
                    .flex_grow_1()
                    .min_w_16()
                    .when(droppable, |this| {
                        let group = group.clone();
                        let node = group.node();
                        this.drag_over::<DragPanel>(|this, _, _, cx| {
                            this.bg(cx.theme().tokens.drop_target)
                        })
                        .on_drop(move |drag: &DragPanel, window, cx| {
                            let ix =
                                (drag.source() == node).then_some(tabs_count.saturating_sub(1));
                            group.drop_panel(drag.clone(), ix, false, window, cx);
                        })
                    }),
            )
            .when(!collapsed, |this| {
                let group = group.clone();
                this.suffix(
                    h_flex()
                        .items_center()
                        .top_0()
                        .inset_e(px(0.), cx)
                        .border_s(px(1.), cx)
                        .border_b_1()
                        .h_full()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().tokens.tab_bar)
                        .px_2()
                        .child(
                            Button::new("dock-zoom-toggle")
                                .icon(if zoomed {
                                    IconName::Minimize
                                } else {
                                    IconName::Maximize
                                })
                                .xsmall()
                                .ghost()
                                .tab_stop(false)
                                .tooltip(if zoomed { "Zoom Out" } else { "Zoom In" })
                                .on_click(move |_, window, cx| {
                                    group.toggle_zoom(window, cx);
                                }),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_active_panel(
        &self,
        panel: AnyView,
        group: &TabGroupContext,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        self.inner.render_active_panel(panel, group, window, cx)
    }

    fn render_drop_indicator(
        &self,
        indicator: DropIndicator,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        self.inner.render_drop_indicator(indicator, window, cx)
    }

    fn render_empty(
        &self,
        group: &TabGroupContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        self.inner.render_empty(group, window, cx)
    }
}
