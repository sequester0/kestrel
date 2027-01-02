//! Compact keyboard-friendly service picker.
//!
//! Opened by `Ctrl+N` and the Welcome panel's "New Connection" button, where no service kind has
//! been chosen yet. Selecting a service closes the picker and immediately opens the matching
//! service-specific connection dialog. The pure selection state is unit-tested without a window.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::dialog::{Confirm, DialogClose, DialogFooter, DialogId};
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::ServiceKind;

use crate::icons::service_brand_icon;
use crate::service_menu::{SERVICE_GROUPS, service_kinds};
use crate::state::ProfilesModel;

/// Keyboard selection state of the service picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServicePickerState {
    selected: usize,
    count: usize,
}

impl Default for ServicePickerState {
    fn default() -> Self {
        Self::new()
    }
}

impl ServicePickerState {
    /// Starts on the first service in the shared menu order.
    pub fn new() -> Self {
        Self {
            selected: 0,
            count: service_kinds().count(),
        }
    }

    /// Index of the highlighted service.
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// Whether the item at `index` is highlighted.
    pub fn is_selected(&self, index: usize) -> bool {
        self.selected == index
    }

    /// The highlighted service.
    pub fn selected_kind(&self) -> ServiceKind {
        service_kinds()
            .nth(self.selected)
            .unwrap_or(ServiceKind::Postgres)
    }

    /// Moves the highlight down one row, wrapping at the end.
    pub fn move_down(&mut self) {
        if self.count > 0 {
            self.selected = (self.selected + 1) % self.count;
        }
    }

    /// Moves the highlight up one row, wrapping at the start.
    pub fn move_up(&mut self) {
        if self.count > 0 {
            self.selected = (self.selected + self.count - 1) % self.count;
        }
    }

    /// Highlights the service at `index` when it is in range.
    pub fn select(&mut self, index: usize) {
        if index < self.count {
            self.selected = index;
        }
    }
}

/// Callback invoked when the user chooses an import action in the picker footer.
pub type ServicePickerImportCallback = Rc<dyn Fn(&mut Window, &mut App)>;

/// Dialog view listing the services grouped like the explorer and title-bar menus.
pub struct ServicePickerDialogView {
    profiles: Entity<ProfilesModel>,
    state: ServicePickerState,
    on_import_dbeaver: Option<ServicePickerImportCallback>,
    on_import_datagrip: Option<ServicePickerImportCallback>,
    dialog_id: Option<DialogId>,
    focus_handle: FocusHandle,
}

impl ServicePickerDialogView {
    /// Builds the picker for `profiles`.
    pub fn new(profiles: Entity<ProfilesModel>, cx: &mut Context<Self>) -> Self {
        Self {
            profiles,
            state: ServicePickerState::new(),
            on_import_dbeaver: None,
            on_import_datagrip: None,
            dialog_id: None,
            focus_handle: cx.focus_handle(),
        }
    }

    /// Attaches an optional DBeaver import action to the picker footer.
    pub fn with_import_dbeaver(mut self, callback: ServicePickerImportCallback) -> Self {
        self.on_import_dbeaver = Some(callback);
        self
    }

    /// Attaches an optional DataGrip import action to the picker footer.
    pub fn with_import_datagrip(mut self, callback: ServicePickerImportCallback) -> Self {
        self.on_import_datagrip = Some(callback);
        self
    }

    fn close_for_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.dialog_id {
            Some(id) => window.close_dialog_by_id(id, cx),
            None => window.close_dialog(cx),
        }
    }

    /// Closes the picker and invokes the optional DBeaver import action.
    fn open_import_dbeaver(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(callback) = self.on_import_dbeaver.clone() else {
            return;
        };
        self.close_for_import(window, cx);
        callback(window, cx);
    }

    /// Closes the picker and invokes the optional DataGrip import action.
    fn open_import_datagrip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(callback) = self.on_import_datagrip.clone() else {
            return;
        };
        self.close_for_import(window, cx);
        callback(window, cx);
    }

    /// Highlights `index` and opens the service-specific connection dialog for it.
    fn choose_index(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.state.select(index);
        self.choose_selected(window, cx);
    }

    /// Closes the picker and immediately opens the connection dialog for the selection.
    fn choose_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let kind = self.state.selected_kind();
        let profiles = self.profiles.clone();
        match self.dialog_id {
            Some(id) => window.close_dialog_by_id(id, cx),
            None => window.close_dialog(cx),
        }
        crate::dialogs::open_new_connection_dialog(kind, profiles, window, cx);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let handled = match event.keystroke.key.as_str() {
            "up" => {
                self.state.move_up();
                true
            }
            "down" => {
                self.state.move_down();
                true
            }
            _ => false,
        };
        if handled {
            cx.stop_propagation();
            cx.notify();
        }
    }
}

impl Focusable for ServicePickerDialogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ServicePickerDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let mut list = v_flex().w_full().min_w_0().gap_1();
        let mut index = 0;

        for (group_index, (group, kinds)) in SERVICE_GROUPS.iter().enumerate() {
            if group_index > 0 {
                list = list.child(div().h(px(4.)));
            }
            list = list.child(
                div()
                    .px_1()
                    .pt_1()
                    .pb_0p5()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .child(*group),
            );
            for &kind in *kinds {
                let row_index = index;
                index += 1;
                let selected = self.state.is_selected(row_index);
                let selector = format!("service-picker-item-{}", kind.label().to_lowercase());
                let mut row = h_flex()
                    .id(("service-picker-item", row_index))
                    .debug_selector(move || selector.clone())
                    .role(Role::MenuItem)
                    .aria_label(kind.label())
                    .aria_selected(selected)
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1p5()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .when(selected, |this| this.bg(theme.list_active))
                    .when(!selected, |this| {
                        this.hover(|this| this.bg(theme.list_hover))
                    })
                    .child(service_brand_icon(kind, px(20.)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .when(selected, |this| this.font_semibold())
                            .child(kind.label()),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose_index(row_index, window, cx);
                    }));
                if selected {
                    row = row.child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Enter"),
                    );
                }
                list = list.child(row);
            }
        }

        v_flex()
            .id("service-picker-dialog")
            .debug_selector(|| "service-picker-dialog".to_string())
            .key_context("ServicePickerDialog")
            .track_focus(&self.focus_handle)
            .w_full()
            .min_w_0()
            .gap_2()
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| {
                cx.stop_propagation();
                this.choose_selected(window, cx);
            }))
            .child(
                div()
                    .px_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Choose a service to connect to."),
            )
            .child(list)
    }
}

/// Opens the service picker; choosing a service opens its connection dialog.
pub fn open_service_picker_dialog(
    profiles: Entity<ProfilesModel>,
    window: &mut Window,
    cx: &mut App,
) {
    open_service_picker_dialog_with_imports(profiles, None, None, window, cx);
}

/// Opens the service picker with an optional DBeaver import action in the footer.
pub fn open_service_picker_dialog_with_import(
    profiles: Entity<ProfilesModel>,
    on_import_dbeaver: Option<ServicePickerImportCallback>,
    window: &mut Window,
    cx: &mut App,
) {
    open_service_picker_dialog_with_imports(profiles, on_import_dbeaver, None, window, cx);
}

/// Opens the service picker with optional DBeaver and DataGrip import actions in the footer.
pub fn open_service_picker_dialog_with_imports(
    profiles: Entity<ProfilesModel>,
    on_import_dbeaver: Option<ServicePickerImportCallback>,
    on_import_datagrip: Option<ServicePickerImportCallback>,
    window: &mut Window,
    cx: &mut App,
) {
    let view = cx.new(|cx| {
        let mut view = ServicePickerDialogView::new(profiles, cx);
        view.on_import_dbeaver = on_import_dbeaver.clone();
        view.on_import_datagrip = on_import_datagrip.clone();
        view
    });
    let dialog_view = view.clone();
    let dialog_id = window.open_dialog(cx, move |dialog, _window, cx| {
        let import_view = dialog_view.clone();
        let has_import_dbeaver = import_view.read(cx).on_import_dbeaver.is_some();
        let has_import_datagrip = import_view.read(cx).on_import_datagrip.is_some();
        let mut footer = DialogFooter::new();
        if has_import_dbeaver {
            let import_view = dialog_view.clone();
            footer = footer.child(
                Button::new("service-picker-import-dbeaver")
                    .debug_selector(|| "service-picker-import-dbeaver".to_string())
                    .ghost()
                    .small()
                    .label("Import from DBeaver…")
                    .on_click(move |_, window, cx| {
                        import_view.update(cx, |this, cx| this.open_import_dbeaver(window, cx));
                    }),
            );
        }
        if has_import_datagrip {
            let import_view = dialog_view.clone();
            footer = footer.child(
                Button::new("service-picker-import-datagrip")
                    .debug_selector(|| "service-picker-import-datagrip".to_string())
                    .ghost()
                    .small()
                    .label("Import from DataGrip…")
                    .on_click(move |_, window, cx| {
                        import_view.update(cx, |this, cx| this.open_import_datagrip(window, cx));
                    }),
            );
        }
        footer = footer.child(DialogClose::new().trigger(|button| button.label("Cancel")));
        let width = if has_import_dbeaver && has_import_datagrip {
            440.
        } else {
            340.
        };
        dialog
            .title("New Connection")
            .w(px(width))
            .child(dialog_view.clone())
            .footer(footer)
    });
    view.update(cx, |this, cx| {
        this.dialog_id = Some(dialog_id);
        this.focus_handle.focus(window, cx);
    });
}

#[cfg(test)]
mod tests {
    use kestrel_core::ServiceKind;

    use super::ServicePickerState;

    #[test]
    fn navigation_wraps_and_follows_menu_order() {
        let mut state = ServicePickerState::new();
        assert_eq!(state.selected_kind(), ServiceKind::Postgres);
        state.move_down();
        assert_eq!(state.selected_kind(), ServiceKind::Mssql);
        state.move_down();
        assert_eq!(state.selected_kind(), ServiceKind::MySql);
        state.move_down();
        assert_eq!(state.selected_kind(), ServiceKind::MongoDb);
        state.move_down();
        assert_eq!(state.selected_kind(), ServiceKind::Elasticsearch);
        state.move_down();
        assert_eq!(state.selected_kind(), ServiceKind::Snowflake);
        state.move_down();
        assert_eq!(state.selected_kind(), ServiceKind::Redis);
        state.move_up();
        assert_eq!(state.selected_kind(), ServiceKind::Snowflake);
        state.move_up();
        assert_eq!(state.selected_kind(), ServiceKind::Elasticsearch);
        state.move_up();
        assert_eq!(state.selected_kind(), ServiceKind::MongoDb);
        state.move_up();
        assert_eq!(state.selected_kind(), ServiceKind::MySql);
        state.move_up();
        assert_eq!(state.selected_kind(), ServiceKind::Mssql);
        state.move_up();
        assert_eq!(state.selected_kind(), ServiceKind::Postgres);
        state.move_up();
        assert_eq!(state.selected_kind(), ServiceKind::Jenkins);
        state.move_down();
        assert_eq!(state.selected_kind(), ServiceKind::Postgres);
    }

    #[test]
    fn select_highlights_the_chosen_index_and_ignores_out_of_range() {
        let mut state = ServicePickerState::new();
        state.select(7);
        assert!(state.is_selected(7));
        assert_eq!(state.selected_kind(), ServiceKind::RabbitMq);
        state.select(99);
        assert_eq!(state.selected(), 7);

        state.select(3);
        assert_eq!(state.selected_kind(), ServiceKind::MongoDb);
    }
}
