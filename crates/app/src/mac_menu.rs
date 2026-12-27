//! The macOS menu bar and the app-level shortcuts that belong to it.

use gpui_kit::component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
use gpui_kit::{App, KeyBinding, Menu, MenuItem, OsAction, PromptLevel, Window};
use kestrel_ui::{
    CloseTab, NewConnection, NewQueryConsole, ReopenClosedTab, ToggleCopilot, ToggleSidebar,
    ToggleTheme,
};

gpui_kit::actions!(
    kestrel_app,
    [
        About,
        Hide,
        HideOthers,
        ShowAll,
        Quit,
        CloseWindow,
        Minimize,
        Zoom,
        ToggleFullScreen
    ]
);

/// Registers the menu actions and shortcuts, then installs the menu bar.
///
/// Runs after `kestrel_ui::init`: the menu reads its shortcut labels from the registered bindings.
pub fn init(cx: &mut App) {
    cx.on_action(|_: &About, cx| {
        with_active_window(cx, |window, cx| {
            let version = concat!("Version ", env!("CARGO_PKG_VERSION"));
            drop(window.prompt(PromptLevel::Info, "Kestrel", Some(version), &["OK"], cx));
        });
    });
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &CloseWindow, cx| {
        with_active_window(cx, |window, _| window.remove_window());
    });
    cx.on_action(|_: &Minimize, cx| {
        with_active_window(cx, |window, _| window.minimize_window());
    });
    cx.on_action(|_: &Zoom, cx| {
        with_active_window(cx, |window, _| window.zoom_window());
    });
    cx.on_action(|_: &ToggleFullScreen, cx| {
        with_active_window(cx, |window, _| window.toggle_fullscreen());
    });

    cx.bind_keys([
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("cmd-alt-h", HideOthers, None),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-shift-w", CloseWindow, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
    ]);
    cx.set_menus(menus());
}

/// Runs `update` on the active window once the current dispatch has released it.
fn with_active_window(cx: &mut App, update: impl FnOnce(&mut Window, &mut App) + 'static) {
    cx.defer(|cx| {
        if let Some(window) = cx.active_window() {
            let _ = window.update(cx, |_, window, cx| update(window, cx));
        }
    });
}

fn menus() -> Vec<Menu> {
    vec![
        Menu::new("Kestrel").items([
            MenuItem::action("About Kestrel", About),
            MenuItem::separator(),
            MenuItem::action("Hide Kestrel", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Kestrel", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Connection", NewConnection),
            MenuItem::action("New Query Console", NewQueryConsole),
            MenuItem::separator(),
            MenuItem::action("Reopen Closed Tab", ReopenClosedTab),
            MenuItem::action("Close Tab", CloseTab),
            MenuItem::action("Close Window", CloseWindow),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Toggle Sidebar", ToggleSidebar),
            MenuItem::action("Toggle AI Copilot", ToggleCopilot),
            MenuItem::action("Toggle Theme", ToggleTheme),
            MenuItem::separator(),
            MenuItem::action("Toggle Full Screen", ToggleFullScreen),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", Zoom),
        ]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_bar_has_the_standard_menus_in_order() {
        let menus = menus();
        let names: Vec<&str> = menus.iter().map(|menu| menu.name.as_ref()).collect();
        assert_eq!(names, ["Kestrel", "File", "Edit", "View", "Window"]);

        let app_items: Vec<&str> = menus[0]
            .items
            .iter()
            .filter_map(|item| match item {
                MenuItem::Action { name, .. } => Some(name.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(
            app_items,
            [
                "About Kestrel",
                "Hide Kestrel",
                "Hide Others",
                "Show All",
                "Quit Kestrel"
            ]
        );
    }
}
