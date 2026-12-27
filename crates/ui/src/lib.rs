//! GPUI user interface shell for Kestrel.

#[cfg(target_os = "macos")]
use gpui_kit::component::input;
use gpui_kit::{App, KeyBinding, NoAction};

use crate::panels::mongo_panel::{RunMongoQuery, StopMongoQuery};
use crate::panels::result_table::{CancelCellEdit, CopyCell, CopyRow, SetCellNull, StartCellEdit};
use crate::panels::sql_panel::{
    CancelQuery, ExpandSnippet, PreviewForeignKeyRow, ResultNavigateBack, ResultNavigateForward,
    RunQuery, ShowCompletions, ShowObjectInfo,
};

gpui_kit::actions!(kestrel, [NewQueryConsole]);

pub mod connection_color;
pub mod connections;
pub mod consoles;
pub mod copilot;
pub mod dialogs;
pub mod dock_skin;
pub mod env_style;
pub mod explorer;
pub mod graph;
pub mod icons;
pub mod islands;
pub mod motion;
pub mod panels;
pub mod runtime;
pub mod service_menu;
pub mod session;
pub mod shortcuts;
pub mod state;
pub mod status_bar;
pub mod syntax;
#[cfg(test)]
pub mod test_support;
pub mod theme;
pub mod update;
pub mod workspace_view;

pub use panels::k8s_terminal_panel::{
    K8sTerminalEvent, K8sTerminalPanel, K8sTerminalState, TerminalServices,
};
pub use workspace_view::{
    CloseTab, NewConnection, ReopenClosedTab, SelectTab, ToggleCopilot, ToggleSidebar, ToggleTheme,
    WorkspaceView,
};

/// Registers global UI behavior (keybindings and the saved theme).
pub fn init(cx: &mut App) {
    syntax::ensure_languages_registered();
    cx.bind_keys([
        KeyBinding::new(shortcuts::NEW_CONNECTION, NewConnection, None),
        KeyBinding::new(shortcuts::NEW_QUERY_CONSOLE, NewQueryConsole, None),
        KeyBinding::new(shortcuts::REOPEN_CLOSED_TAB, ReopenClosedTab, None),
        KeyBinding::new(shortcuts::TOGGLE_THEME, ToggleTheme, None),
        KeyBinding::new(shortcuts::TOGGLE_SIDEBAR, ToggleSidebar, None),
        KeyBinding::new(shortcuts::TOGGLE_COPILOT, ToggleCopilot, None),
        KeyBinding::new(shortcuts::RUN_QUERY, RunQuery, Some("SqlPanel")),
        KeyBinding::new("escape", CancelQuery, Some("SqlPanel")),
        KeyBinding::new(shortcuts::RUN_QUERY, RunMongoQuery, Some("MongoPanel")),
        KeyBinding::new("escape", StopMongoQuery, Some("MongoPanel")),
        KeyBinding::new(shortcuts::COPY_CELL, CopyCell, Some("SqlResultGrid")),
        KeyBinding::new(shortcuts::COPY_ROW, CopyRow, Some("SqlResultGrid")),
        KeyBinding::new("f2", StartCellEdit, Some("SqlResultGrid")),
        KeyBinding::new(shortcuts::SET_CELL_NULL, SetCellNull, Some("SqlResultGrid")),
        KeyBinding::new(
            shortcuts::RESULT_BACK,
            ResultNavigateBack,
            Some("SqlResultGrid"),
        ),
        KeyBinding::new(
            shortcuts::RESULT_FORWARD,
            ResultNavigateForward,
            Some("SqlResultGrid"),
        ),
        KeyBinding::new(
            shortcuts::PREVIEW_ROW,
            PreviewForeignKeyRow,
            Some("SqlResultGrid"),
        ),
        KeyBinding::new("escape", CancelCellEdit, Some("ResultCellEditor > Input")),
        KeyBinding::new("tab", ExpandSnippet, Some("SqlEditor > Input")),
        KeyBinding::new(
            shortcuts::SHOW_COMPLETIONS,
            ShowCompletions,
            Some("SqlEditor > Input"),
        ),
        KeyBinding::new(
            shortcuts::SHOW_OBJECT_INFO,
            ShowObjectInfo,
            Some("SqlEditor > Input"),
        ),
        KeyBinding::new(
            shortcuts::SHOW_OBJECT_INFO,
            ShowObjectInfo,
            Some("SqlEditor"),
        ),
        // Keep terminal control keys out of the global shortcuts while the terminal is focused.
        KeyBinding::new("tab", NoAction {}, Some("KubeTerminal")),
        KeyBinding::new("shift-tab", NoAction {}, Some("KubeTerminal")),
        KeyBinding::new("ctrl-n", NoAction {}, Some("KubeTerminal")),
        KeyBinding::new("ctrl-b", NoAction {}, Some("KubeTerminal")),
        KeyBinding::new("ctrl-shift-l", NoAction {}, Some("KubeTerminal")),
    ]);
    cx.bind_keys(
        shortcuts::SELECT_TAB
            .into_iter()
            .enumerate()
            .map(|(index, keys)| KeyBinding::new(keys, SelectTab(index), None)),
    );
    // Control keys belong to the shell, so the Mac clipboard shortcuts are the Command ones.
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-w", CloseTab, None),
        KeyBinding::new("cmd-c", input::Copy, Some("KubeTerminal")),
        KeyBinding::new("cmd-v", input::Paste, Some("KubeTerminal")),
        // macOS can reserve Ctrl+Space for switching keyboard layouts.
        KeyBinding::new("alt-escape", ShowCompletions, Some("SqlEditor > Input")),
    ]);
    theme::restore_theme(cx);
}
