//! Terminal session infrastructure for Kestrel.
//!
//! This crate has no UI toolkit dependency: it prepares isolated shell sessions, encodes keys and
//! paste input, drives a real `alacritty_terminal` emulator over a PTY (or an in-memory scripted
//! backend for tests), and opens external terminal windows.

pub mod backend;
pub mod external;
pub mod keys;
pub mod session_dir;
pub mod shell;

/// Re-export of the terminal emulator crate for UI renderers and demo backends.
pub use alacritty_terminal;

pub use backend::{
    EventSink, PtyBackend, ScriptedBackend, TermHandle, TerminalBackend, TerminalEvent,
    TerminalListener, TerminalSession, TerminalSize,
};
pub use external::{ExternalTerminalLauncher, SystemExternalLauncher};
pub use keys::{Key, Modifiers, encode_key, encode_paste};
pub use session_dir::{
    SessionDir, SessionLease, default_shells_root, remove_session_dir, sweep_stale_sessions,
    sweep_stale_sessions_in,
};
pub use shell::{
    PreparedShell, ShellKind, ShellMode, ShellSpec, discover_shell, find_executable, find_kubectl,
    format_title, prepare_embedded_shell, prepare_external_shell, prepare_shell, prepare_shell_in,
    quote_bash, quote_fish, quote_posix, quote_powershell, quote_zsh, sanitize_label,
};
