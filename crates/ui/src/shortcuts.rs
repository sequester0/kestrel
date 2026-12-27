//! Keyboard shortcuts that differ between platforms, and their on-screen labels.

use gpui_kit::component::kbd::Kbd;
use gpui_kit::{Keystroke, SharedString};

/// Command plus the given keys on macOS, Control plus the same keys on Windows and Linux.
macro_rules! command {
    ($keys:literal) => {
        if cfg!(target_os = "macos") {
            concat!("cmd-", $keys)
        } else {
            concat!("ctrl-", $keys)
        }
    };
}

pub const NEW_CONNECTION: &str = command!("n");
/// `Cmd+Shift+Q` logs the user out of macOS, so the Mac uses the "new tab" shortcut instead.
pub const NEW_QUERY_CONSOLE: &str = if cfg!(target_os = "macos") {
    "cmd-t"
} else {
    "ctrl-shift-q"
};
pub const TOGGLE_THEME: &str = command!("shift-t");
pub const TOGGLE_SIDEBAR: &str = command!("b");
pub const TOGGLE_COPILOT: &str = command!("shift-i");
pub const RUN_QUERY: &str = command!("enter");
pub const COPY_CELL: &str = command!("c");
pub const COPY_ROW: &str = command!("shift-c");
/// The key labelled "delete" on Mac keyboards is Backspace.
pub const SET_CELL_NULL: &str = if cfg!(target_os = "macos") {
    "cmd-backspace"
} else {
    "ctrl-delete"
};
/// Stays on Control everywhere: `Cmd+Q` quits and `Cmd+Space` opens Spotlight on macOS.
pub const PREVIEW_ROW: &str = "ctrl-q";
pub const SHOW_COMPLETIONS: &str = "ctrl-space";
pub const RESULT_BACK: &str = "alt-left";
pub const RESULT_FORWARD: &str = "alt-right";
pub const SHOW_OBJECT_INFO: &str = "alt-f1";

/// Formats a shortcut the way the current platform writes it, such as `⌘N` or `Ctrl+N`.
pub fn label(shortcut: &'static str) -> SharedString {
    match Keystroke::parse(shortcut) {
        Ok(keystroke) => Kbd::format(&keystroke).into(),
        Err(_) => shortcut.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_follow_the_platform() {
        let labels = [
            NEW_CONNECTION,
            NEW_QUERY_CONSOLE,
            TOGGLE_THEME,
            TOGGLE_SIDEBAR,
            TOGGLE_COPILOT,
            RUN_QUERY,
            COPY_CELL,
            SET_CELL_NULL,
            PREVIEW_ROW,
            SHOW_COMPLETIONS,
            RESULT_BACK,
            RESULT_FORWARD,
            SHOW_OBJECT_INFO,
        ]
        .map(label);
        let expected = if cfg!(target_os = "macos") {
            [
                "⌘N", "⌘T", "⇧⌘T", "⌘B", "⇧⌘I", "⌘⏎", "⌘C", "⌘⌫", "⌃Q", "⌃Space", "⌥←", "⌥→", "⌥F1",
            ]
        } else {
            [
                "Ctrl+N",
                "Ctrl+Shift+Q",
                "Ctrl+Shift+T",
                "Ctrl+B",
                "Ctrl+Shift+I",
                "Ctrl+Enter",
                "Ctrl+C",
                "Ctrl+Delete",
                "Ctrl+Q",
                "Ctrl+Space",
                "Alt+Left",
                "Alt+Right",
                "Alt+F1",
            ]
        };
        assert_eq!(labels.each_ref().map(|label| label.as_ref()), expected);
    }
}
