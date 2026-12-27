//! Embedded Kubernetes terminal panel backed by `kestrel-terminal`.
//!
//! The panel owns one interactive shell session scoped to a Kubernetes connection profile. It
//! renders the terminal with a custom GPUI element, resolves ANSI colors for the active theme,
//! dispatches keyboard/mouse/clipboard input (including Turkish Q AltGr text through the GPUI
//! input handler), and tears sessions down off the UI thread. All terminal services come from the
//! [`TerminalServices`] global; when it is absent the panel renders a clean "Terminal unavailable"
//! state and never spawns a real shell.

mod element;
mod palette;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel as DockPanel, PanelEvent};
use gpui_kit::component::input;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{ConnectionProfile, CoreResult, Environment, ServiceKind, ShellContext};
use kestrel_terminal::alacritty_terminal::grid::Scroll;
use kestrel_terminal::alacritty_terminal::index::{Column, Line, Point as TermPoint, Side};
use kestrel_terminal::alacritty_terminal::selection::{Selection, SelectionType};
use kestrel_terminal::alacritty_terminal::term::TermMode;
use kestrel_terminal::{
    EventSink, ExternalTerminalLauncher, Key, Modifiers as TerminalModifiers, TermHandle,
    TerminalBackend, TerminalEvent, TerminalSession, TerminalSize, encode_key, encode_paste,
    find_kubectl, prepare_embedded_shell, remove_session_dir,
};
use tokio::sync::mpsc::UnboundedReceiver;
use uuid::Uuid;

use crate::env_style;
use crate::icons::service_brand_icon;
use crate::runtime;
use crate::runtime::TokioRuntime;

use self::element::TerminalElement;

/// Debounce applied before forwarding a grid resize to the PTY.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(50);
/// Coalescing cadence for terminal wakeups so heavy output cannot cause repaint storms.
const WAKEUP_COALESCE: Duration = Duration::from_millis(8);

/// Shared terminal services installed by the application entry point.
#[derive(Clone)]
pub struct TerminalServices {
    /// Backend used to spawn embedded terminal sessions.
    pub backend: Arc<dyn TerminalBackend>,
    /// Launcher used for external terminal windows.
    pub launcher: Arc<dyn ExternalTerminalLauncher>,
}

impl Global for TerminalServices {}

impl TerminalServices {
    /// Reads the installed terminal services, if any.
    pub fn global(cx: &App) -> Option<&Self> {
        cx.try_global::<Self>()
    }
}

/// Lifecycle state of the terminal panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum K8sTerminalState {
    /// No session is active.
    Idle,
    /// A shell session is being prepared and spawned off the UI thread.
    Starting,
    /// The shell session is alive.
    Running,
    /// The shell exited with an optional exit code; its output stays visible.
    Exited(Option<i32>),
    /// The terminal is blocked by a profile or connection constraint.
    Blocked(String),
    /// Spawning or configuring the terminal failed.
    Failed(String),
}

/// Events emitted by [`K8sTerminalPanel`] for the workspace to handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum K8sTerminalEvent {
    /// Open a detached external terminal for this connection and namespace.
    OpenExternal {
        /// Connection profile the terminal belongs to.
        connection_id: Uuid,
        /// Optional namespace override.
        namespace: Option<String>,
    },
    /// The user asked to edit the connection profile.
    EditConnection(Uuid),
    /// The user asked to restart the shell; the workspace should re-run the Prod safety gate.
    RequestRestart,
}

struct SpawnedSession {
    session: Box<dyn TerminalSession>,
    warnings: Vec<String>,
    session_dir: PathBuf,
}

struct SelectionAnchor {
    point: TermPoint,
    kind: SelectionType,
}

#[derive(Clone, Copy)]
pub(crate) struct PointerGeometry {
    bounds: Bounds<Pixels>,
    cell_width: Pixels,
    cell_height: Pixels,
    cols: u16,
    rows: u16,
}

/// A dockable interactive Kubernetes terminal panel.
pub struct K8sTerminalPanel {
    profile: ConnectionProfile,
    shell_context: ShellContext,
    /// Namespace explicitly requested when the terminal was opened, or `None` when the namespace
    /// should be re-resolved from the live profile on restart.
    requested_namespace: Option<String>,
    tab_title: SharedString,
    focus_handle: FocusHandle,
    services: Option<TerminalServices>,
    simulated: bool,
    /// Demo and test simulations never touch a real cluster, so a read-only profile may still
    /// run the in-memory shell when the workspace opened it through the simulated gate.
    allow_simulated_read_only: bool,
    state: K8sTerminalState,
    session: Option<Arc<dyn TerminalSession>>,
    term: Option<TermHandle>,
    session_dir: Option<PathBuf>,
    shell_warnings: Vec<String>,
    warnings_dismissed: bool,
    kubectl_missing: bool,
    kubectl_banner_dismissed: bool,
    pending_paste: Option<String>,
    marked_text: Option<String>,
    last_grid_cols: u16,
    last_grid_rows: u16,
    cell_width: u16,
    cell_height: u16,
    sent_size: Option<TerminalSize>,
    pending_resize: Option<TerminalSize>,
    resize_task: Option<Task<()>>,
    resize_seq: u64,
    generation: u64,
    spawn_task: Option<Task<()>>,
    event_task: Option<Task<()>>,
    selecting: bool,
    selection_anchor: Option<SelectionAnchor>,
}

impl K8sTerminalPanel {
    /// Creates a terminal panel and starts its shell when the profile allows it.
    pub fn new(
        profile: ConnectionProfile,
        shell_context: ShellContext,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(profile, shell_context, None, false, cx)
    }

    /// Creates a terminal panel while remembering the originally requested namespace override.
    pub fn new_with_requested_namespace(
        profile: ConnectionProfile,
        shell_context: ShellContext,
        requested_namespace: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(profile, shell_context, requested_namespace, false, cx)
    }

    /// Creates a terminal panel that may run a simulated shell despite a read-only profile.
    ///
    /// Only the workspace demo gate uses this: the demo profile points at a Production cluster
    /// but the simulated backend executes no real commands.
    pub fn new_with_simulated_read_only(
        profile: ConnectionProfile,
        shell_context: ShellContext,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(profile, shell_context, None, true, cx)
    }

    /// Simulated-read-only constructor that also remembers the requested namespace override.
    pub fn new_with_simulated_read_only_and_requested_namespace(
        profile: ConnectionProfile,
        shell_context: ShellContext,
        requested_namespace: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(profile, shell_context, requested_namespace, true, cx)
    }

    fn new_inner(
        profile: ConnectionProfile,
        shell_context: ShellContext,
        requested_namespace: Option<String>,
        allow_simulated_read_only: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let services = cx.try_global::<TerminalServices>().cloned();
        let simulated = services
            .as_ref()
            .is_some_and(|services| services.backend.simulated());
        let kubectl_missing = Self::detect_kubectl_missing(simulated);
        let shell_warnings = shell_context.warnings.clone();
        let tab_title = SharedString::from(format!("{} — Terminal", profile.name));
        let mut this = Self {
            profile,
            shell_context,
            requested_namespace,
            tab_title,
            focus_handle: cx.focus_handle(),
            services,
            simulated,
            allow_simulated_read_only,
            state: K8sTerminalState::Idle,
            session: None,
            term: None,
            session_dir: None,
            shell_warnings,
            warnings_dismissed: false,
            kubectl_missing,
            kubectl_banner_dismissed: false,
            pending_paste: None,
            marked_text: None,
            last_grid_cols: 0,
            last_grid_rows: 0,
            cell_width: 0,
            cell_height: 0,
            sent_size: None,
            pending_resize: None,
            resize_task: None,
            resize_seq: 0,
            generation: 0,
            spawn_task: None,
            event_task: None,
            selecting: false,
            selection_anchor: None,
        };
        this.begin_lifecycle(cx);
        this
    }

    /// Sets the label shown in the dock tab while the tab is open.
    pub fn set_tab_title(&mut self, title: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.tab_title = title.into();
        cx.notify();
    }

    /// Namespace the shell session is scoped to.
    pub fn namespace(&self) -> &str {
        &self.shell_context.namespace
    }

    /// The namespace override requested when this terminal was opened, if any.
    pub fn requested_namespace(&self) -> Option<&str> {
        self.requested_namespace.as_deref()
    }

    /// The connection profile shown by this panel.
    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    fn allows_simulated_read_only(&self) -> bool {
        self.allow_simulated_read_only && self.simulated
    }

    /// Current lifecycle state.
    pub fn state(&self) -> &K8sTerminalState {
        &self.state
    }

    /// Shared terminal handle, once a session exists.
    pub fn term(&self) -> Option<TermHandle> {
        self.term.clone()
    }

    /// Whether a multi-line paste is waiting for production confirmation.
    pub fn pending_paste(&self) -> Option<&str> {
        self.pending_paste.as_deref()
    }

    /// The focus handle used for terminal keyboard input.
    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    fn detect_kubectl_missing(simulated: bool) -> bool {
        !simulated && find_kubectl().is_none()
    }

    fn refresh_kubectl_missing(&mut self) {
        self.kubectl_missing = Self::detect_kubectl_missing(self.simulated);
    }

    fn read_only_reason() -> String {
        "A shell can't enforce Read-Only. Turn it off on this connection first.".to_string()
    }

    fn begin_lifecycle(&mut self, cx: &mut Context<Self>) {
        if self.profile.kind != ServiceKind::Kubernetes {
            self.state = K8sTerminalState::Blocked(
                "Interactive Kubernetes terminals are only available for Kubernetes connections."
                    .to_string(),
            );
            return;
        }
        if self.profile.read_only && !self.allows_simulated_read_only() {
            self.state = K8sTerminalState::Blocked(Self::read_only_reason());
            return;
        }
        if self.services.is_none() {
            self.state = K8sTerminalState::Idle;
            return;
        }
        self.spawn_session(cx);
    }

    fn desired_terminal_size(&self) -> TerminalSize {
        let cols = if self.last_grid_cols >= TerminalSize::MIN_COLS {
            self.last_grid_cols
        } else {
            80
        };
        let rows = if self.last_grid_rows >= TerminalSize::MIN_ROWS {
            self.last_grid_rows
        } else {
            24
        };
        let cell_width = if self.cell_width > 0 {
            self.cell_width
        } else {
            8
        };
        let cell_height = if self.cell_height > 0 {
            self.cell_height
        } else {
            18
        };
        TerminalSize::new(cols, rows, cell_width, cell_height)
    }

    fn stop_tasks(&mut self) {
        self.spawn_task = None;
        self.event_task = None;
        self.resize_task = None;
        self.resize_seq = self.resize_seq.wrapping_add(1);
        self.generation = self.generation.wrapping_add(1);
        self.pending_resize = None;
    }

    fn spawn_session(&mut self, cx: &mut Context<Self>) {
        let Some(services) = self.services.clone() else {
            return;
        };
        let generation = self.generation.wrapping_add(1);
        self.generation = generation;
        self.spawn_task = None;
        self.event_task = None;
        self.resize_task = None;
        self.resize_seq = self.resize_seq.wrapping_add(1);
        self.pending_resize = None;
        self.pending_paste = None;
        self.marked_text = None;
        self.sent_size = None;
        self.session = None;
        self.term = None;
        self.session_dir = None;
        self.selection_anchor = None;
        self.selecting = false;
        self.state = K8sTerminalState::Starting;
        self.shell_warnings = self.shell_context.warnings.clone();
        self.warnings_dismissed = false;
        self.refresh_kubectl_missing();

        let size = self.desired_terminal_size();
        let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel::<TerminalEvent>();
        let sink: EventSink = Arc::new(move |event| {
            let _ = events_tx.send(event);
        });
        let backend = services.backend.clone();
        let connection_name = self.profile.name.clone();
        let context = self.shell_context.clone();
        let prepared_task =
            runtime::spawn_blocking_io(cx, move || -> CoreResult<SpawnedSession> {
                let prepared = prepare_embedded_shell(&connection_name, &context, None)?;
                let warnings = prepared.warnings.clone();
                let session_dir = prepared.session_dir.clone();
                let spec = prepared.spec;
                match backend.spawn(spec, size, sink) {
                    Ok(session) => Ok(SpawnedSession {
                        session,
                        warnings,
                        session_dir,
                    }),
                    Err(error) => {
                        let _ = remove_session_dir(&session_dir);
                        Err(error)
                    }
                }
            });

        self.spawn_task = Some(cx.spawn(async move |this, cx| {
            let outcome = prepared_task.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    if let Ok(spawned) = outcome {
                        let session: Arc<dyn TerminalSession> = Arc::from(spawned.session);
                        Self::dispose_session_off_ui(Some(session), Some(spawned.session_dir), cx);
                    }
                    return;
                }
                match outcome {
                    Ok(spawned) => {
                        this.on_session_spawned(spawned, events_rx, size, cx);
                    }
                    Err(error) => {
                        this.spawn_task = None;
                        this.state = K8sTerminalState::Failed(error.to_string());
                        cx.notify();
                    }
                }
            });
        }));
        cx.notify();
    }

    fn on_session_spawned(
        &mut self,
        spawned: SpawnedSession,
        events_rx: UnboundedReceiver<TerminalEvent>,
        spawn_size: TerminalSize,
        cx: &mut Context<Self>,
    ) {
        self.spawn_task = None;
        self.shell_warnings = spawned.warnings;
        self.warnings_dismissed = false;
        let session: Arc<dyn TerminalSession> = Arc::from(spawned.session);
        let term = session.term();
        self.term = Some(term);
        self.session = Some(session);
        self.session_dir = Some(spawned.session_dir);
        self.sent_size = Some(spawn_size);
        self.state = K8sTerminalState::Running;

        let desired = self.desired_terminal_size();
        if desired != spawn_size {
            self.pending_resize = Some(desired);
            self.schedule_resize(cx);
        }

        let generation = self.generation;
        self.start_event_task(events_rx, generation, cx);
        cx.notify();
    }

    fn start_event_task(
        &mut self,
        mut events_rx: UnboundedReceiver<TerminalEvent>,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        self.event_task = Some(cx.spawn(async move |this, cx| {
            while let Some(event) = events_rx.recv().await {
                let mut wakeup = false;
                let mut exited: Option<Option<i32>> = None;
                match event {
                    TerminalEvent::Wakeup => wakeup = true,
                    TerminalEvent::Exited(code) => exited = Some(code),
                }
                while let Ok(next) = events_rx.try_recv() {
                    match next {
                        TerminalEvent::Wakeup => wakeup = true,
                        TerminalEvent::Exited(code) => exited = Some(code),
                    }
                }
                let stop = exited.is_some();
                let _ = this.update(cx, |this, cx| {
                    if this.generation != generation {
                        return;
                    }
                    if let Some(code) = exited {
                        if !matches!(this.state, K8sTerminalState::Exited(_)) {
                            this.state = K8sTerminalState::Exited(code);
                            cx.notify();
                        }
                    } else if wakeup {
                        cx.notify();
                    }
                });
                if stop {
                    break;
                }
                cx.background_executor().timer(WAKEUP_COALESCE).await;
            }
        }));
    }

    fn report_grid_size(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width: u16,
        cell_height: u16,
        cx: &mut Context<Self>,
    ) {
        let cols = cols.max(TerminalSize::MIN_COLS);
        let rows = rows.max(TerminalSize::MIN_ROWS);
        let cell_width = cell_width.max(1);
        let cell_height = cell_height.max(1);
        if self.last_grid_cols == cols
            && self.last_grid_rows == rows
            && self.cell_width == cell_width
            && self.cell_height == cell_height
        {
            return;
        }
        self.last_grid_cols = cols;
        self.last_grid_rows = rows;
        self.cell_width = cell_width;
        self.cell_height = cell_height;
        if self.session.is_some() {
            let size = TerminalSize::new(cols, rows, cell_width, cell_height);
            if self.sent_size != Some(size) {
                self.pending_resize = Some(size);
                self.schedule_resize(cx);
            }
        }
    }

    fn schedule_resize(&mut self, cx: &mut Context<Self>) {
        self.resize_seq = self.resize_seq.wrapping_add(1);
        let seq = self.resize_seq;
        self.resize_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RESIZE_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                if this.resize_seq != seq {
                    return;
                }
                this.apply_pending_resize(cx);
            });
        }));
    }

    fn apply_pending_resize(&mut self, cx: &mut Context<Self>) {
        let Some(size) = self.pending_resize.take() else {
            return;
        };
        if let Some(session) = &self.session {
            if self.sent_size == Some(size) {
                return;
            }
            if let Err(error) = session.resize(size) {
                tracing::debug!(error = %error, "Kubernetes terminal resize failed");
            }
            self.sent_size = Some(size);
        }
        cx.notify();
    }

    fn term_mode(&self) -> TermMode {
        self.term
            .as_ref()
            .map(|term| *term.lock().mode())
            .unwrap_or(TermMode::empty())
    }

    fn write_bytes(&mut self, data: &[u8], cx: &mut Context<Self>) {
        if data.is_empty() || !matches!(self.state, K8sTerminalState::Running) {
            return;
        }
        let Some(session) = &self.session else {
            return;
        };
        if let Err(error) = session.write(data) {
            tracing::debug!(error = %error, "Kubernetes terminal write failed");
        }
        let _ = cx;
    }

    fn copy_selection(&mut self, clear_selection: bool, cx: &mut Context<Self>) -> bool {
        let Some(term) = &self.term else {
            return false;
        };
        let (text, has_selection) = {
            let mut guard = term.lock();
            let text = guard.selection_to_string();
            let has_selection = text.as_deref().is_some_and(|value| !value.is_empty());
            if clear_selection {
                guard.selection = None;
            }
            (text, has_selection)
        };
        if has_selection {
            if let Some(text) = text {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            if clear_selection {
                cx.notify();
            }
        }
        has_selection
    }

    fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        self.handle_paste_text(text, cx);
    }

    fn handle_paste_text(&mut self, text: String, cx: &mut Context<Self>) {
        if self.pending_paste.is_some()
            || text.is_empty()
            || !matches!(self.state, K8sTerminalState::Running)
        {
            return;
        }
        let bracketed = self.term_mode().contains(TermMode::BRACKETED_PASTE);
        let multiline = text.contains('\n') || text.contains('\r');
        let production = self.profile.environment == Environment::Prod && !self.simulated;
        if production && multiline && !bracketed {
            self.pending_paste = Some(text);
            cx.notify();
            return;
        }
        self.write_paste_text(&text, bracketed, cx);
    }

    fn write_paste_text(&mut self, text: &str, bracketed: bool, cx: &mut Context<Self>) {
        let bytes = encode_paste(text, bracketed);
        self.write_bytes(&bytes, cx);
    }

    /// Confirms a pending production multi-line paste.
    pub fn confirm_paste(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.pending_paste.take() {
            let bracketed = self.term_mode().contains(TermMode::BRACKETED_PASTE);
            self.write_paste_text(&text, bracketed, cx);
        }
        cx.notify();
    }

    /// Cancels a pending production multi-line paste.
    pub fn cancel_paste(&mut self, cx: &mut Context<Self>) {
        self.pending_paste = None;
        cx.notify();
    }

    fn clear_terminal(&mut self, cx: &mut Context<Self>) {
        if let Some(term) = &self.term {
            let mut guard = term.lock();
            guard.selection = None;
            guard.grid_mut().clear_history();
        }
        if matches!(self.state, K8sTerminalState::Running) {
            self.write_bytes(b"\x0c", cx);
        }
        cx.notify();
    }

    fn open_external(&mut self, cx: &mut Context<Self>) {
        if self.simulated {
            return;
        }
        let namespace = self.shell_context.namespace.trim();
        cx.emit(K8sTerminalEvent::OpenExternal {
            connection_id: self.profile.id,
            namespace: (!namespace.is_empty()).then(|| namespace.to_string()),
        });
    }

    fn request_edit_connection(&mut self, cx: &mut Context<Self>) {
        cx.emit(K8sTerminalEvent::EditConnection(self.profile.id));
    }

    fn request_restart(&mut self, cx: &mut Context<Self>) {
        cx.emit(K8sTerminalEvent::RequestRestart);
    }

    /// Stops the active shell, cleans up its session directory off the UI thread and clears state.
    pub fn shutdown(&mut self, cx: &mut Context<Self>) {
        self.stop_session(cx);
        self.state = K8sTerminalState::Idle;
        cx.notify();
    }

    /// Restarts the shell after the workspace has re-run the production safety gate.
    pub fn restart(&mut self, cx: &mut Context<Self>) {
        self.stop_session(cx);
        self.begin_lifecycle(cx);
        cx.notify();
    }

    /// Applies a live profile snapshot and restarts the shell under the existing safety gate.
    pub fn restart_with_profile(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        self.profile = profile;
        self.refresh_kubectl_missing();
        self.restart(cx);
    }

    /// Replaces both the profile and the freshly resolved shell context, then restarts the shell.
    pub fn restart_with(
        &mut self,
        profile: ConnectionProfile,
        shell_context: ShellContext,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.profile = profile;
        self.shell_context = shell_context;
        self.refresh_kubectl_missing();
        self.restart(cx);
    }

    fn stop_session(&mut self, cx: &mut Context<Self>) {
        self.stop_tasks();
        self.pending_paste = None;
        self.marked_text = None;
        self.selection_anchor = None;
        self.selecting = false;
        self.sent_size = None;
        let session = self.session.take();
        self.term = None;
        let session_dir = self.session_dir.take();
        if session.is_some() || session_dir.is_some() {
            Self::dispose_session_off_ui(session, session_dir, cx);
        }
    }

    fn dispose_session_off_ui(
        session: Option<Arc<dyn TerminalSession>>,
        session_dir: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let work = move || -> CoreResult<()> {
            if let Some(session) = session {
                let result = session.shutdown();
                if let Some(dir) = &session_dir {
                    let _ = remove_session_dir(dir);
                }
                result
            } else {
                if let Some(dir) = &session_dir {
                    let _ = remove_session_dir(dir);
                }
                Ok(())
            }
        };
        if cx.try_global::<TokioRuntime>().is_some() {
            runtime::spawn_blocking_io(cx, work).detach();
        } else {
            let _ = std::thread::spawn(move || {
                let _ = work();
            });
        }
    }

    /// Updates the panel after a profile edit or deletion.
    pub fn set_profile(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        let old = self.profile.clone();
        let environment_changed = old.environment != profile.environment;
        let parameters_changed = connection_parameters_changed(&old, &profile);
        self.profile = profile;
        self.refresh_kubectl_missing();
        if self.profile.read_only && !self.allows_simulated_read_only() {
            self.stop_session(cx);
            self.state = K8sTerminalState::Blocked(Self::read_only_reason());
            cx.notify();
            return;
        }
        if environment_changed || parameters_changed {
            self.stop_session(cx);
            self.state = K8sTerminalState::Blocked(
                "Connection settings changed; restart the terminal to open a fresh shell."
                    .to_string(),
            );
            cx.notify();
            return;
        }
        cx.notify();
    }

    /// Marks the profile as removed and stops its shell.
    pub fn mark_missing(&mut self, cx: &mut Context<Self>) {
        self.stop_session(cx);
        self.state = K8sTerminalState::Blocked("This connection profile was deleted.".to_string());
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        let key = keystroke.key.to_ascii_lowercase();

        // Keep all terminal input out of the PTY while the production paste confirmation is open.
        if self.pending_paste.is_some() {
            if key == "escape" || key == "esc" {
                self.cancel_paste(cx);
            }
            cx.stop_propagation();
            return;
        }

        // Windows Turkish Q AltGr arrives as Ctrl+Alt plus a printable key_char; let the input
        // handler deliver it as text instead of encoding a Ctrl+Alt control byte.
        if modifiers.control && modifiers.alt && keystroke.key_char.is_some() {
            return;
        }
        if modifiers.platform {
            return;
        }

        if modifiers.control && !modifiers.alt {
            if key == "c" {
                if modifiers.shift {
                    self.copy_selection(false, cx);
                } else if !self.copy_selection(true, cx) {
                    self.write_bytes(&[0x03], cx);
                }
                cx.stop_propagation();
                return;
            }
            if key == "v" {
                self.paste_from_clipboard(cx);
                cx.stop_propagation();
                return;
            }
        }

        let mode = self.term_mode();
        let terminal_modifiers =
            TerminalModifiers::new(modifiers.shift, modifiers.alt, modifiers.control);
        if let Some(mapped) = mapped_key(&key, modifiers.shift) {
            let bytes = encode_key(mapped, terminal_modifiers, mode);
            self.write_bytes(&bytes, cx);
            cx.stop_propagation();
            return;
        }

        if modifiers.control
            && !modifiers.alt
            && let Some(ch) = shortcut_char(&key, keystroke.key_char.as_deref())
        {
            let bytes = encode_key(Key::Char(ch), terminal_modifiers, mode);
            self.write_bytes(&bytes, cx);
            cx.stop_propagation();
            return;
        }

        if modifiers.alt
            && !modifiers.control
            && let Some(ch) = shortcut_char(&key, keystroke.key_char.as_deref())
        {
            let bytes = encode_key(Key::Char(ch), terminal_modifiers, mode);
            self.write_bytes(&bytes, cx);
            cx.stop_propagation();
            return;
        }

        // Printable text (including composed characters) flows through `replace_text_in_range`.
        if keystroke.key_char.is_some() {
            return;
        }
        if !modifiers.modified() && key == "space" {
            self.write_bytes(b" ", cx);
            cx.stop_propagation();
        }
    }

    fn viewport_point(&self, row: usize, col: usize) -> Option<TermPoint> {
        let term = self.term.as_ref()?.lock();
        let offset = term.grid().display_offset() as i32;
        Some(TermPoint::new(Line(row as i32 - offset), Column(col)))
    }

    fn update_selection(
        &mut self,
        anchor: TermPoint,
        end: TermPoint,
        kind: SelectionType,
        cx: &mut Context<Self>,
    ) {
        if kind == SelectionType::Simple && anchor == end {
            return;
        }
        let Some(term) = &self.term else {
            return;
        };
        let (start, end) = if anchor <= end {
            (anchor, end)
        } else {
            (end, anchor)
        };
        let mut selection = Selection::new(kind, start, Side::Left);
        selection.update(end, Side::Right);
        let mut guard = term.lock();
        guard.selection = Some(selection);
        drop(guard);
        cx.notify();
    }

    fn cell_at(position: Point<Pixels>, geometry: PointerGeometry) -> (usize, usize) {
        let rel_x = (position.x - geometry.bounds.origin.x).as_f32();
        let rel_y = (position.y - geometry.bounds.origin.y).as_f32();
        let col = (rel_x / geometry.cell_width.as_f32()).floor() as i64;
        let row = (rel_y / geometry.cell_height.as_f32()).floor() as i64;
        let col = col.clamp(0, geometry.cols.saturating_sub(1) as i64) as usize;
        let row = row.clamp(0, geometry.rows.saturating_sub(1) as i64) as usize;
        (row, col)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        geometry: PointerGeometry,
        cx: &mut Context<Self>,
    ) {
        if self.pending_paste.is_some() || self.term.is_none() {
            return;
        }
        let (row, col) = Self::cell_at(event.position, geometry);
        let Some(point) = self.viewport_point(row, col) else {
            return;
        };
        let kind = if event.click_count >= 3 {
            SelectionType::Lines
        } else if event.click_count == 2 {
            SelectionType::Semantic
        } else {
            SelectionType::Simple
        };
        self.selection_anchor = Some(SelectionAnchor { point, kind });
        self.selecting = true;
        if kind == SelectionType::Simple {
            if let Some(term) = &self.term {
                term.lock().selection = None;
            }
        } else {
            self.update_selection(point, point, kind, cx);
        }
        cx.notify();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        geometry: PointerGeometry,
        cx: &mut Context<Self>,
    ) {
        if !self.selecting {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.selecting = false;
            return;
        }
        let Some(anchor) = self.selection_anchor.as_ref() else {
            return;
        };
        let anchor_point = anchor.point;
        let kind = anchor.kind;
        let (row, col) = Self::cell_at(event.position, geometry);
        let Some(point) = self.viewport_point(row, col) else {
            return;
        };
        self.update_selection(anchor_point, point, kind, cx);
    }

    fn on_mouse_up(&mut self, cx: &mut Context<Self>) {
        if self.selecting {
            self.selecting = false;
            cx.notify();
        }
    }

    fn on_scroll(
        &mut self,
        event: &ScrollEvent,
        geometry: PointerGeometry,
        cx: &mut Context<Self>,
    ) {
        if self.pending_paste.is_some() {
            return;
        }
        let delta = event.delta.pixel_delta(geometry.cell_height);
        let dy = delta.y.as_f32();
        if dy == 0.0 {
            return;
        }
        let wheel_up = dy > 0.0;
        let step = geometry.cell_height.as_f32().max(1.0);
        let notches = ((dy.abs() / step).round() as i32).max(1);
        let mode = self.term_mode();
        let (row, col) = Self::cell_at(event.position, geometry);

        if !event.modifiers.shift && mode.intersects(TermMode::MOUSE_MODE) {
            let mut button = if wheel_up { 64 } else { 65 };
            if event.modifiers.alt {
                button += 8;
            }
            if event.modifiers.control {
                button += 16;
            }
            let mut sequence = String::new();
            for _ in 0..notches {
                sequence.push_str(&format!("\x1b[<{};{};{}M", button, col + 1, row + 1));
            }
            self.write_bytes(sequence.as_bytes(), cx);
            cx.stop_propagation();
            return;
        }

        if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
            let key = if wheel_up { Key::Up } else { Key::Down };
            let app_cursor = mode.contains(TermMode::APP_CURSOR);
            let bytes = encode_key(key, TerminalModifiers::NONE, app_cursor);
            for _ in 0..notches {
                self.write_bytes(&bytes, cx);
            }
            cx.stop_propagation();
            return;
        }

        if let Some(term) = &self.term {
            let mut guard = term.lock();
            let lines = if wheel_up { notches } else { -notches };
            guard.scroll_display(Scroll::Delta(lines));
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn header_label(&self) -> String {
        let mut label = format!("{} › {}", self.profile.name, self.shell_context.context);
        let namespace = self.shell_context.namespace.trim();
        if !namespace.is_empty() {
            label.push_str(&format!(" · {namespace}"));
        }
        label
    }

    fn render_header(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let simulated = self.simulated;
        let has_clear = self.term.is_some();
        h_flex()
            .id("k8s-terminal-header")
            .debug_selector(|| "k8s-terminal-header".to_string())
            .h(px(38.0))
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .px_3()
            .bg(theme.secondary.opacity(0.45))
            .border_b_1()
            .border_color(theme.border)
            .child(service_brand_icon(ServiceKind::Kubernetes, px(16.0)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_medium()
                    .child(self.header_label()),
            )
            .child(env_style::tag(self.profile.environment))
            .when(simulated, |this| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(3.0))
                        .bg(theme.info.opacity(0.16))
                        .text_color(theme.info)
                        .text_xs()
                        .font_semibold()
                        .child("[DEMO]"),
                )
            })
            .child(
                Button::new("k8s-terminal-open-external")
                    .ghost()
                    .xsmall()
                    .label("Open External")
                    .disabled(simulated || self.services.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.open_external(cx))),
            )
            .child(
                Button::new("k8s-terminal-clear")
                    .ghost()
                    .xsmall()
                    .label("Clear")
                    .disabled(!has_clear)
                    .on_click(cx.listener(|this, _, _, cx| this.clear_terminal(cx))),
            )
            .child(
                Button::new("k8s-terminal-restart")
                    .ghost()
                    .xsmall()
                    .label("Restart Shell")
                    .on_click(cx.listener(|this, _, _, cx| this.request_restart(cx))),
            )
            .into_any_element()
    }

    fn render_warning_banner(
        &mut self,
        id: &'static str,
        dismiss_id: &'static str,
        message: String,
        dismiss: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let dismiss = Arc::new(dismiss);
        h_flex()
            .id(id)
            .debug_selector(move || id.to_string())
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .px_3()
            .py_1()
            .bg(theme.warning.opacity(0.12))
            .border_b_1()
            .border_color(theme.warning.opacity(0.25))
            .text_xs()
            .text_color(theme.warning)
            .child(div().flex_1().min_w_0().child(message))
            .child(
                Button::new(dismiss_id)
                    .ghost()
                    .xsmall()
                    .label("Dismiss")
                    .on_click(cx.listener(move |this, _, _, cx| dismiss(this, cx))),
            )
            .into_any_element()
    }

    fn render_terminal_surface(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity();
        let term = self.term.clone();
        let focus_handle = self.focus_handle.clone();
        let surface = div()
            .id("k8s-terminal-surface")
            .test_support()
            .debug_selector(|| "k8s-terminal-surface".to_string())
            .relative()
            .size_full()
            .min_w_0()
            .min_h_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.focus_handle.focus(window, cx);
                }),
            )
            .child(TerminalElement::new(view, focus_handle, term).size_full())
            .into_any_element();

        if matches!(self.state, K8sTerminalState::Starting) {
            let theme = cx.theme().clone();
            div()
                .relative()
                .size_full()
                .child(surface)
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(theme.background.opacity(0.75))
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Starting shell…"),
                )
                .into_any_element()
        } else {
            surface
        }
    }

    fn render_card(
        title: &'static str,
        detail: String,
        action: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let mut card = v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .p_6()
            .bg(theme.background)
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child(title),
            )
            .child(
                div()
                    .max_w(px(520.0))
                    .text_center()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(detail),
            );
        if let Some(element) = action {
            card = card.child(element);
        }
        card.into_any_element()
    }

    fn render_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.services.is_none() {
            return Self::render_card(
                "Terminal unavailable",
                "Terminal services are not configured for this build.".to_string(),
                None,
                cx,
            );
        }
        match &self.state {
            K8sTerminalState::Blocked(reason) => {
                let reason = reason.clone();
                let button = Button::new("k8s-terminal-edit-connection")
                    .primary()
                    .small()
                    .label("Edit Connection")
                    .on_click(cx.listener(|this, _, _, cx| this.request_edit_connection(cx)))
                    .into_any_element();
                Self::render_card("Terminal blocked", reason, Some(button), cx)
            }
            K8sTerminalState::Failed(reason) => {
                let reason = reason.clone();
                let button = Button::new("k8s-terminal-retry")
                    .primary()
                    .small()
                    .label("Restart Shell")
                    .on_click(cx.listener(|this, _, _, cx| this.request_restart(cx)))
                    .into_any_element();
                Self::render_card("Terminal failed", reason, Some(button), cx)
            }
            K8sTerminalState::Idle => {
                let button = Button::new("k8s-terminal-idle-restart")
                    .primary()
                    .small()
                    .label("Restart Shell")
                    .on_click(cx.listener(|this, _, _, cx| this.request_restart(cx)))
                    .into_any_element();
                Self::render_card(
                    "Terminal stopped",
                    "The shell session is not running.".to_string(),
                    Some(button),
                    cx,
                )
            }
            K8sTerminalState::Starting
            | K8sTerminalState::Running
            | K8sTerminalState::Exited(_) => self.render_terminal_surface(cx),
        }
    }

    fn render_exited_footer(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let K8sTerminalState::Exited(code) = self.state else {
            return None;
        };
        let theme = cx.theme().clone();
        let text = match code {
            Some(code) => format!("Shell exited (code {code})"),
            None => "Shell exited".to_string(),
        };
        Some(
            h_flex()
                .id("k8s-terminal-exited-footer")
                .debug_selector(|| "k8s-terminal-exited-footer".to_string())
                .h(px(30.0))
                .w_full()
                .min_w_0()
                .flex_shrink_0()
                .items_center()
                .gap_2()
                .px_3()
                .bg(theme.secondary.opacity(0.4))
                .border_t_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(div().flex_1().min_w_0().child(text))
                .child(
                    Button::new("k8s-terminal-exited-restart")
                        .ghost()
                        .xsmall()
                        .label("Restart Shell")
                        .on_click(cx.listener(|this, _, _, cx| this.request_restart(cx))),
                )
                .into_any_element(),
        )
    }

    fn render_paste_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.pending_paste.as_ref()?;
        let theme = cx.theme().clone();
        Some(
            div()
                .id("k8s-terminal-paste-dialog")
                .debug_selector(|| "k8s-terminal-paste-dialog".to_string())
                .occlude()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.background.opacity(0.72))
                .child(
                    v_flex()
                        .id("k8s-terminal-paste-card")
                        .w(px(460.0))
                        .max_w_full()
                        .gap_3()
                        .p_4()
                        .rounded(theme.radius_lg)
                        .bg(theme.background)
                        .border_1()
                        .border_color(theme.warning.opacity(0.6))
                        .child(
                            div()
                                .text_base()
                                .font_semibold()
                                .child("Paste into production shell?"),
                        )
                        .child(div().text_sm().text_color(theme.muted_foreground).child(
                            "The pasted text spans multiple lines and bracketed paste is \
                                     off. Each line will run immediately against production.",
                        ))
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .items_center()
                                .child(
                                    Button::new("k8s-terminal-paste-cancel")
                                        .ghost()
                                        .small()
                                        .label("Cancel")
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.cancel_paste(cx)),
                                        ),
                                )
                                .child(
                                    Button::new("k8s-terminal-paste-confirm")
                                        .danger()
                                        .small()
                                        .label("Paste anyway")
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.confirm_paste(cx)),
                                        ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Focusable for K8sTerminalPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for K8sTerminalPanel {}
impl EventEmitter<K8sTerminalEvent> for K8sTerminalPanel {}

impl BasePanel for K8sTerminalPanel {
    fn panel_name(&self) -> &'static str {
        "K8sTerminalPanel"
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.shutdown(cx);
    }
}

impl DockPanel for K8sTerminalPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(self.tab_title.clone())
    }

    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let namespace = self.shell_context.namespace.trim();
        h_flex()
            .gap_2()
            .items_center()
            .child(service_brand_icon(ServiceKind::Kubernetes, px(16.0)))
            .when(self.profile.environment == Environment::Prod, |this| {
                this.child(
                    div()
                        .size(px(8.0))
                        .rounded_full()
                        .flex_shrink_0()
                        .bg(theme.danger),
                )
            })
            .child(self.tab_title.clone())
            .when(!namespace.is_empty(), |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("· {namespace}")),
                )
            })
    }
}

impl Render for K8sTerminalPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let header = self.render_header(cx);
        let body = self.render_body(cx);
        let exited_footer = self.render_exited_footer(cx);
        let paste_dialog = self.render_paste_dialog(cx);
        let prod_warning =
            (!self.simulated && self.profile.environment == Environment::Prod).then(|| {
                h_flex()
                    .id("k8s-terminal-prod-warning")
                    .debug_selector(|| "k8s-terminal-prod-warning".to_string())
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .px_3()
                    .py_1()
                    .bg(theme.danger.opacity(0.1))
                    .border_b_1()
                    .border_color(theme.danger.opacity(0.25))
                    .text_xs()
                    .font_medium()
                    .text_color(theme.danger)
                    .child("PRODUCTION: commands run directly against this cluster")
                    .into_any_element()
            });
        let kubectl_banner = (self.kubectl_missing
            && !self.simulated
            && !self.kubectl_banner_dismissed)
            .then(|| {
                self.render_warning_banner(
                    "k8s-terminal-kubectl-banner",
                    "k8s-terminal-kubectl-dismiss",
                    "kubectl not found on Kestrel's PATH".to_string(),
                    |this, cx| {
                        this.kubectl_banner_dismissed = true;
                        cx.notify();
                    },
                    cx,
                )
            });
        let shell_warning =
            (!self.warnings_dismissed && !self.shell_warnings.is_empty()).then(|| {
                let message = self.shell_warnings.join(" · ");
                self.render_warning_banner(
                    "k8s-terminal-warnings-banner",
                    "k8s-terminal-warnings-dismiss",
                    message,
                    |this, cx| {
                        this.warnings_dismissed = true;
                        cx.notify();
                    },
                    cx,
                )
            });

        let mut root = v_flex()
            .id("k8s-terminal-panel")
            .debug_selector(|| "k8s-terminal-panel".to_string())
            .key_context("KubeTerminal")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.on_key_down(event, window, cx);
            }))
            // Only macOS: elsewhere the toolkit sends its copy action for Ctrl+C, which has to
            // reach `on_key_down` to interrupt the running command.
            .when(cfg!(target_os = "macos"), |root| {
                root.on_action(cx.listener(|this, _: &input::Copy, _, cx| {
                    this.copy_selection(false, cx);
                }))
                .on_action(cx.listener(|this, _: &input::Paste, _, cx| {
                    this.paste_from_clipboard(cx);
                }))
            })
            .relative()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(header);
        if let Some(warning) = prod_warning {
            root = root.child(warning);
        }
        if let Some(banner) = kubectl_banner {
            root = root.child(banner);
        }
        if let Some(banner) = shell_warning {
            root = root.child(banner);
        }
        root = root.child(div().flex_1().min_h_0().w_full().min_w_0().child(body));
        if let Some(footer) = exited_footer {
            root = root.child(footer);
        }
        if let Some(dialog) = paste_dialog {
            root = root.child(dialog);
        }
        root
    }
}

impl Drop for K8sTerminalPanel {
    fn drop(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.spawn_task = None;
        self.event_task = None;
        self.resize_task = None;
        let session = self.session.take();
        let session_dir = self.session_dir.take();
        if session.is_some() || session_dir.is_some() {
            let _ = std::thread::spawn(move || {
                if let Some(session) = session {
                    let _ = session.shutdown();
                }
                if let Some(dir) = &session_dir {
                    let _ = remove_session_dir(dir);
                }
            });
        }
    }
}

impl EntityInputHandler for K8sTerminalPanel {
    fn text_for_range(
        &mut self,
        _range: std::ops::Range<usize>,
        _adjusted_range: &mut Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        None
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        self.marked_text
            .as_ref()
            .map(|text| 0..text.encode_utf16().count())
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_text = None;
    }

    fn paste(&mut self, item: ClipboardItem, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.handle_paste_text(text, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text = None;
        if text.is_empty() || self.pending_paste.is_some() {
            return;
        }
        let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
        self.write_bytes(normalized.as_bytes(), cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<std::ops::Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Store the uncommitted IME preedit without sending it to the PTY. The final committed
        // text arrives through `replace_text_in_range`.
        if self.pending_paste.is_some() {
            return;
        }
        self.marked_text = if new_text.is_empty() {
            None
        } else {
            Some(new_text.to_string())
        };
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: std::ops::Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        None
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        self.pending_paste.is_none() && matches!(self.state, K8sTerminalState::Running)
    }
}

fn mapped_key(key: &str, shift: bool) -> Option<Key> {
    Some(match key {
        "enter" | "return" => Key::Enter,
        "tab" => {
            if shift {
                Key::BackTab
            } else {
                Key::Tab
            }
        }
        "backtab" => Key::BackTab,
        "backspace" => Key::Backspace,
        "escape" | "esc" => Key::Escape,
        "insert" => Key::Insert,
        "delete" => Key::Delete,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" | "page_up" => Key::PageUp,
        "pagedown" | "page_down" => Key::PageDown,
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        _ => return None,
    })
}

fn shortcut_char(key: &str, key_char: Option<&str>) -> Option<char> {
    if key == "space" {
        return Some(' ');
    }
    let mut chars = key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return Some(ch);
    }
    let mut chars = key_char?.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return Some(ch);
    }
    None
}

fn connection_parameters_changed(left: &ConnectionProfile, right: &ConnectionProfile) -> bool {
    left.kind != right.kind
        || left.host != right.host
        || left.port != right.port
        || left.database != right.database
        || left.auth_source != right.auth_source
        || left.auth != right.auth
        || left.tls != right.tls
        || left.read_only != right.read_only
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    use gpui_kit::component::{ActiveTheme as _, Root};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        App, AppContext as _, ClipboardItem, Entity, EntityInputHandler as _, InputEvent as _,
        Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
        ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px,
    };
    use kestrel_core::{
        AuthMethod, ConnectionProfile, CoreResult, Environment, InMemoryProfileStore,
        InMemorySecretStore, ProfileService, ProviderRegistry, SecretStore, ServiceKind,
        ShellContext,
    };
    use kestrel_terminal::alacritty_terminal::grid::Dimensions;
    use kestrel_terminal::alacritty_terminal::index::{Column, Line, Point as TermPoint, Side};
    use kestrel_terminal::alacritty_terminal::selection::{Selection, SelectionType};
    use kestrel_terminal::alacritty_terminal::term::TermMode;
    use kestrel_terminal::alacritty_terminal::vte::ansi::{Color, NamedColor};
    use kestrel_terminal::{
        EventSink, ExternalTerminalLauncher, PreparedShell, ScriptedBackend, TerminalBackend,
        TerminalSession, TerminalSize,
    };

    use super::element::{FrameSnapshot, snapshot_term};
    use super::palette::AnsiPalette;
    use super::{
        K8sTerminalEvent, K8sTerminalPanel, K8sTerminalState, TerminalServices, TokioRuntime,
    };
    use crate::state::AppServices;
    use crate::test_support::TestAiAssistant;

    type EventLog = Rc<RefCell<Vec<K8sTerminalEvent>>>;

    struct NoopLauncher;

    impl ExternalTerminalLauncher for NoopLauncher {
        fn launch(&self, _prepared: &PreparedShell) -> CoreResult<()> {
            Ok(())
        }
    }

    /// Scripted backend reporting itself as a real backend for production-gate tests.
    struct NonSimulatedBackend {
        inner: Arc<ScriptedBackend>,
    }

    impl TerminalBackend for NonSimulatedBackend {
        fn simulated(&self) -> bool {
            false
        }

        fn spawn(
            &self,
            spec: kestrel_terminal::ShellSpec,
            size: TerminalSize,
            events: EventSink,
        ) -> CoreResult<Box<dyn TerminalSession>> {
            self.inner.spawn(spec, size, events)
        }
    }

    fn profile(environment: Environment, read_only: bool) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "demo-cluster",
            ServiceKind::Kubernetes,
            environment,
            "",
            AuthMethod::Kubeconfig {
                path: None,
                context: "prod-cluster".to_string(),
            },
        );
        profile.database = Some("payments".to_string());
        profile.read_only = read_only;
        profile
    }

    fn shell_context() -> ShellContext {
        ShellContext {
            kubeconfig: "{}".to_string(),
            context: "prod-cluster".to_string(),
            namespace: "payments".to_string(),
            warnings: Vec::new(),
        }
    }

    fn install_globals(cx: &mut App, backend: Option<Arc<dyn TerminalBackend>>) {
        gpui_kit::init(cx);
        crate::init(cx);
        let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        let profiles = Arc::new(ProfileService::new(
            Arc::new(InMemoryProfileStore::new()),
            secrets.clone(),
        ));
        cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
        cx.set_global(AppServices {
            profiles,
            secrets,
            providers: Arc::new(ProviderRegistry::new()),
            ai: Arc::new(TestAiAssistant::new()),
            startup_warning: None,
        });
        if let Some(backend) = backend {
            cx.set_global(TerminalServices {
                backend,
                launcher: Arc::new(NoopLauncher),
            });
        }
    }

    fn build_panel(
        cx: &mut TestAppContext,
        backend: Option<Arc<dyn TerminalBackend>>,
        profile: ConnectionProfile,
        context: ShellContext,
    ) -> (Entity<K8sTerminalPanel>, &mut VisualTestContext, EventLog) {
        cx.executor().allow_parking();
        cx.update(|cx| install_globals(cx, backend));
        let captured: Rc<RefCell<Option<Entity<K8sTerminalPanel>>>> = Rc::new(RefCell::new(None));
        let capture = captured.clone();
        let events: EventLog = Rc::new(RefCell::new(Vec::new()));
        let events_for_sub = events.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let panel = cx.new(|cx| K8sTerminalPanel::new(profile, context, cx));
            capture.borrow_mut().replace(panel.clone());
            let subscription = cx.subscribe(
                &panel,
                move |_root, _panel, event: &K8sTerminalEvent, _cx| {
                    events_for_sub.borrow_mut().push(event.clone());
                },
            );
            subscription.detach();
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the terminal panel");
        (panel, vcx, events)
    }

    fn scripted_panel(
        cx: &mut TestAppContext,
        profile: ConnectionProfile,
        context: ShellContext,
    ) -> (
        Entity<K8sTerminalPanel>,
        &mut VisualTestContext,
        Arc<ScriptedBackend>,
        EventLog,
    ) {
        let backend = Arc::new(ScriptedBackend::new());
        let backend_for_services: Arc<dyn TerminalBackend> = backend.clone();
        let (panel, vcx, events) = build_panel(cx, Some(backend_for_services), profile, context);
        (panel, vcx, backend, events)
    }

    fn running_panel(
        cx: &mut TestAppContext,
        profile: ConnectionProfile,
        context: ShellContext,
    ) -> (
        Entity<K8sTerminalPanel>,
        &mut VisualTestContext,
        Arc<ScriptedBackend>,
    ) {
        let (panel, vcx, backend, _events) = scripted_panel(cx, profile, context);
        let mut ready = false;
        for _ in 0..600 {
            vcx.executor().advance_clock(Duration::from_millis(20));
            vcx.run_until_parked();
            if panel.read_with(vcx, |panel, _| {
                matches!(panel.state, K8sTerminalState::Running) && panel.term.is_some()
            }) {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            ready,
            "terminal did not settle: state={:?}",
            panel.read_with(vcx, |panel, _| panel.state.clone())
        );
        vcx.update(|window, cx| window.render_frame(cx));
        (panel, vcx, backend)
    }

    fn settle(vcx: &mut VisualTestContext, mut ready: impl FnMut(&mut VisualTestContext) -> bool) {
        for _ in 0..600 {
            vcx.executor().advance_clock(Duration::from_millis(20));
            vcx.run_until_parked();
            if ready(vcx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        vcx.run_until_parked();
        assert!(ready(vcx), "the terminal did not settle");
    }

    fn focus_panel(panel: &Entity<K8sTerminalPanel>, vcx: &mut VisualTestContext) {
        let handle = panel.read_with(vcx, |panel, _| panel.focus_handle.clone());
        vcx.update(|window, cx| {
            window.focus(&handle, cx);
            window.render_frame(cx);
        });
    }

    fn frame_text(frame: &FrameSnapshot) -> String {
        let mut output = String::new();
        for row in 0..frame.rows {
            for col in 0..frame.cols {
                if let Some(cell) = frame.cell(row, col)
                    && !cell.spacer
                {
                    output.push(cell.ch);
                }
            }
            output.push('\n');
        }
        output
    }

    fn snapshot_panel(
        panel: &Entity<K8sTerminalPanel>,
        vcx: &mut VisualTestContext,
    ) -> FrameSnapshot {
        let term = panel.read_with(vcx, |panel, _| panel.term.clone().expect("term"));
        let (cols, rows) = {
            let guard = term.lock();
            (guard.columns(), guard.screen_lines())
        };
        let palette = vcx.update(|_, cx| AnsiPalette::from_theme(cx.theme()));
        snapshot_term(&term, &palette, cols, rows)
    }

    #[gpui_kit::test]
    fn scripted_backend_renders_text_ansi_alt_screen_and_dsr_replies(cx: &mut TestAppContext) {
        let (panel, vcx, backend) =
            running_panel(cx, profile(Environment::Dev, false), shell_context());
        backend.feed(b"hello \x1b[31mred\x1b[0m\r\n\x1b[?1049hALT\x1b[?1049l\x1b[6n");
        vcx.update(|window, cx| window.render_frame(cx));

        let frame = snapshot_panel(&panel, vcx);
        let text = frame_text(&frame);
        assert!(text.contains("hello red"), "{text}");
        assert!(!text.contains("ALT"), "alt screen must restore: {text}");
        assert!(!frame.mode.contains(TermMode::ALT_SCREEN));

        let palette = vcx.update(|_, cx| AnsiPalette::from_theme(cx.theme()));
        let red = palette.resolve(Color::Named(NamedColor::Red));
        let cell = frame.cell(0, 6).expect("red cell");
        assert_eq!(cell.fg, red, "ANSI red must resolve through the palette");
        assert_eq!(cell.ch, 'r');

        let writes = backend.writes();
        let reply = writes
            .iter()
            .find(|write| write.starts_with(b"\x1b[") && write.ends_with(b"R"));
        assert!(
            reply.is_some(),
            "ESC[6n must be answered through the terminal writer slot, got {writes:?}"
        );
    }

    #[gpui_kit::test]
    fn ctrl_c_copies_selection_and_otherwise_sends_interrupt(cx: &mut TestAppContext) {
        let (panel, vcx, backend) =
            running_panel(cx, profile(Environment::Dev, false), shell_context());
        focus_panel(&panel, vcx);
        backend.feed(b"hello");
        let term = panel.read_with(vcx, |panel, _| panel.term.clone().expect("term"));
        {
            let mut guard = term.lock();
            let mut selection = Selection::new(
                SelectionType::Simple,
                TermPoint::new(Line(0), Column(0)),
                Side::Left,
            );
            selection.update(TermPoint::new(Line(0), Column(4)), Side::Right);
            guard.selection = Some(selection);
        }
        let before = backend.writes().len();
        vcx.update(|window, cx| window.press("ctrl-c", cx));
        let clipboard = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard.as_deref(), Some("hello"));
        assert_eq!(
            backend.writes().len(),
            before,
            "copying must not write to the PTY"
        );
        assert!(
            term.lock().selection.is_none(),
            "Ctrl+C clears the selection after copying"
        );

        vcx.update(|window, cx| window.press("ctrl-c", cx));
        let writes = backend.writes();
        assert_eq!(
            writes.last().map(Vec::as_slice),
            Some(&b"\x03"[..]),
            "Ctrl+C without selection sends an interrupt"
        );
    }

    #[cfg(target_os = "macos")]
    #[gpui_kit::test]
    fn command_shortcuts_use_the_clipboard_and_leave_the_shell_alone(cx: &mut TestAppContext) {
        let (panel, vcx, backend) =
            running_panel(cx, profile(Environment::Dev, false), shell_context());
        focus_panel(&panel, vcx);
        backend.feed(b"hello");
        let term = panel.read_with(vcx, |panel, _| panel.term.clone().expect("term"));
        let mut selection = Selection::new(
            SelectionType::Simple,
            TermPoint::new(Line(0), Column(0)),
            Side::Left,
        );
        selection.update(TermPoint::new(Line(0), Column(4)), Side::Right);
        term.lock().selection = Some(selection);

        let before = backend.writes().len();
        vcx.update(|window, cx| window.press("cmd-c", cx));
        let clipboard = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard.as_deref(), Some("hello"));
        assert_eq!(backend.writes().len(), before);

        vcx.update(|window, cx| window.press("cmd-v", cx));
        let pasted = backend.writes()[before..].concat();
        assert!(
            pasted.windows(5).any(|bytes| bytes == b"hello"),
            "Cmd+V pastes into the shell, got {pasted:?}"
        );
    }

    #[gpui_kit::test]
    fn turkish_altgr_text_arrives_as_utf8_without_control_codes(cx: &mut TestAppContext) {
        let (panel, vcx, backend) =
            running_panel(cx, profile(Environment::Dev, false), shell_context());
        focus_panel(&panel, vcx);
        let text = "@{}[]\\|ğşıİ";
        let before = backend.writes().len();
        vcx.update(|window, cx| window.input(text, cx));
        let written: Vec<u8> = backend.writes()[before..]
            .iter()
            .flat_map(|write| write.iter().copied())
            .collect();
        assert_eq!(String::from_utf8(written).expect("utf8"), text);

        // Windows AltGr arrives as Ctrl+Alt with a printable key_char.
        let before = backend.writes().len();
        vcx.update(|window, cx| {
            for ch in text.chars() {
                window.dispatch_keystroke(
                    Keystroke {
                        modifiers: Modifiers {
                            control: true,
                            alt: true,
                            ..Modifiers::default()
                        },
                        key: "q".to_string(),
                        key_char: Some(ch.to_string()),
                    },
                    cx,
                );
            }
        });
        let written: Vec<u8> = backend.writes()[before..]
            .iter()
            .flat_map(|write| write.iter().copied())
            .collect();
        assert_eq!(String::from_utf8(written.clone()).expect("utf8"), text);
        assert!(
            written.iter().all(|byte| *byte >= 0x20 || *byte == b'\r'),
            "AltGr characters must not turn into control bytes: {written:?}"
        );
    }

    #[gpui_kit::test]
    fn kube_terminal_context_delivers_tab_ctrl_b_and_ctrl_n_to_the_pty(cx: &mut TestAppContext) {
        let (panel, vcx, backend) =
            running_panel(cx, profile(Environment::Dev, false), shell_context());
        focus_panel(&panel, vcx);

        // The workspace handles this action in the app; without a handler the key would pass anyway.
        vcx.update(|_, cx| {
            cx.on_action(|_: &crate::ToggleTheme, _| {});
        });

        for (key, expected) in [
            ("tab", b"\t".as_slice()),
            ("shift-tab", b"\x1b[Z".as_slice()),
            ("ctrl-b", b"\x02".as_slice()),
            ("ctrl-n", b"\x0e".as_slice()),
            ("ctrl-shift-l", b"\x0c".as_slice()),
        ] {
            let before = backend.writes().len();
            vcx.update(|window, cx| window.press(key, cx));
            let writes = backend.writes();
            assert!(
                writes[before..].iter().any(|write| write == expected),
                "{key} must reach the terminal, got {:?}",
                &writes[before..]
            );
        }
    }

    #[gpui_kit::test]
    fn production_multiline_paste_without_bracketed_paste_requires_confirmation(
        cx: &mut TestAppContext,
    ) {
        let scripted = Arc::new(ScriptedBackend::new());
        let backend: Arc<dyn TerminalBackend> = Arc::new(NonSimulatedBackend {
            inner: scripted.clone(),
        });
        let (panel, vcx, _events) = build_panel(
            cx,
            Some(backend),
            profile(Environment::Prod, false),
            shell_context(),
        );
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(panel.state, K8sTerminalState::Running) && panel.term.is_some()
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));
        focus_panel(&panel, vcx);

        vcx.update(|_, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string("one\ntwo".to_string()))
        });
        let before = scripted.writes().len();
        vcx.update(|window, cx| window.press("ctrl-v", cx));
        assert!(
            panel.read_with(vcx, |panel, _| panel.pending_paste.is_some()),
            "Prod multi-line paste without bracketed paste opens the confirmation"
        );
        assert_eq!(
            scripted.writes().len(),
            before,
            "nothing may be written before confirmation"
        );

        panel.update(vcx, |panel, cx| panel.confirm_paste(cx));
        let writes = scripted.writes();
        assert_eq!(
            &writes[before..],
            &[b"one\rtwo".to_vec()],
            "confirmed paste normalizes newlines"
        );
    }

    #[gpui_kit::test]
    fn blocked_read_only_panel_spawns_no_session_and_shows_edit_connection(
        cx: &mut TestAppContext,
    ) {
        let (panel, vcx, backend, events) =
            scripted_panel(cx, profile(Environment::Dev, true), shell_context());
        vcx.update(|window, cx| window.render_frame(cx));
        let state = panel.read_with(vcx, |panel, _| panel.state.clone());
        match state {
            K8sTerminalState::Blocked(reason) => {
                assert!(reason.to_lowercase().contains("read-only"), "{reason}");
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
        assert!(
            backend.term().is_none(),
            "a read-only panel must never spawn a session"
        );
        let button = vcx.update(|window, _| window.find("k8s-terminal-edit-connection"));
        assert!(button.visible(), "Edit Connection action must be visible");
        vcx.update(|window, cx| window.click("k8s-terminal-edit-connection", cx));
        assert_eq!(
            events.borrow().clone(),
            vec![K8sTerminalEvent::EditConnection(
                panel.read_with(vcx, |panel, _| panel.profile.id)
            )]
        );
    }

    #[gpui_kit::test]
    fn missing_services_shows_unavailable_without_spawning(cx: &mut TestAppContext) {
        let (panel, vcx, _events) =
            build_panel(cx, None, profile(Environment::Dev, false), shell_context());
        vcx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.state.clone()),
            K8sTerminalState::Idle
        );
        assert!(panel.read_with(vcx, |panel, _| panel.services.is_none()));
        assert!(panel.read_with(vcx, |panel, _| panel.term.is_none()));
    }

    #[gpui_kit::test]
    fn set_profile_stops_shell_on_read_only_environment_or_parameter_change(
        cx: &mut TestAppContext,
    ) {
        let (panel, vcx, _backend) =
            running_panel(cx, profile(Environment::Dev, false), shell_context());
        let mut updated = panel.read_with(vcx, |panel, _| panel.profile.clone());
        updated.host = "other.example".to_string();
        panel.update(vcx, |panel, cx| panel.set_profile(updated.clone(), cx));
        assert!(matches!(
            panel.read_with(vcx, |panel, _| panel.state.clone()),
            K8sTerminalState::Blocked(_)
        ));
        assert!(panel.read_with(vcx, |panel, _| panel.term.is_none()));

        let (panel, vcx, _backend) =
            running_panel(cx, profile(Environment::Dev, false), shell_context());
        let mut updated = panel.read_with(vcx, |panel, _| panel.profile.clone());
        updated.environment = Environment::Prod;
        panel.update(vcx, |panel, cx| panel.set_profile(updated, cx));
        assert!(matches!(
            panel.read_with(vcx, |panel, _| panel.state.clone()),
            K8sTerminalState::Blocked(_)
        ));

        panel.update(vcx, |panel, cx| panel.mark_missing(cx));
        assert!(matches!(
            panel.read_with(vcx, |panel, _| panel.state.clone()),
            K8sTerminalState::Blocked(reason) if reason.contains("deleted")
        ));
    }

    #[gpui_kit::test]
    fn mouse_selection_and_scrollback_work_without_panicking(cx: &mut TestAppContext) {
        let (panel, vcx, backend) =
            running_panel(cx, profile(Environment::Dev, false), shell_context());
        focus_panel(&panel, vcx);
        backend.feed(b"alpha beta\r\ngamma delta");
        vcx.update(|window, cx| window.render_frame(cx));

        let bounds = vcx.update(|window, _| window.find("k8s-terminal-surface").bounds());
        let start = bounds.origin + point(px(1.0), px(2.0));
        let end = start + point(px(70.0), px(2.0));
        vcx.update(|window, cx| {
            window.dispatch_event(
                MouseDownEvent {
                    position: start,
                    button: MouseButton::Left,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseMoveEvent {
                    position: end,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseUpEvent {
                    position: end,
                    button: MouseButton::Left,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
            window.render_frame(cx);
        });
        let selected = panel.read_with(vcx, |panel, _| {
            panel
                .term
                .as_ref()
                .and_then(|term| term.lock().selection_to_string())
        });
        assert!(selected.is_some_and(|text| !text.is_empty()));

        vcx.update(|window, cx| {
            window.dispatch_event(
                ScrollEvent {
                    position: start,
                    delta: ScrollDelta::Lines(point(0.0, 1.0)),
                    ..ScrollEvent::default()
                }
                .to_platform_input(),
                cx,
            );
            window.render_frame(cx);
        });
    }

    #[gpui_kit::test]
    fn ime_preedit_is_not_written_until_commit(cx: &mut TestAppContext) {
        let (panel, vcx, backend) =
            running_panel(cx, profile(Environment::Dev, false), shell_context());
        let before = backend.writes().len();

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.replace_and_mark_text_in_range(None, "ği", None, window, cx);
            });
        });
        assert_eq!(
            backend.writes().len(),
            before,
            "uncommitted IME preedit must not be written to the PTY"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.marked_text.clone()),
            Some("ği".to_string())
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.replace_text_in_range(None, "ğ", window, cx);
            });
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.marked_text.clone()),
            None,
            "commit clears the marked preedit text"
        );
        let written: Vec<u8> = backend.writes()[before..]
            .iter()
            .flat_map(|write| write.iter().copied())
            .collect();
        assert_eq!(String::from_utf8(written).expect("utf8"), "ğ");
    }

    #[gpui_kit::test]
    fn pending_prod_paste_blocks_pty_input_and_escape_cancels(cx: &mut TestAppContext) {
        let scripted = Arc::new(ScriptedBackend::new());
        let backend: Arc<dyn TerminalBackend> = Arc::new(NonSimulatedBackend {
            inner: scripted.clone(),
        });
        let (panel, vcx, _events) = build_panel(
            cx,
            Some(backend),
            profile(Environment::Prod, false),
            shell_context(),
        );
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(panel.state, K8sTerminalState::Running) && panel.term.is_some()
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));
        focus_panel(&panel, vcx);

        vcx.update(|_, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string("one\ntwo".to_string()));
        });
        let before = scripted.writes().len();
        vcx.update(|window, cx| window.press("ctrl-v", cx));
        assert!(
            panel.read_with(vcx, |panel, _| panel.pending_paste.is_some()),
            "prod multi-line paste must wait for confirmation"
        );

        vcx.update(|window, cx| {
            window.input("x", cx);
            window.press("enter", cx);
            window.press("ctrl-c", cx);
            window.press("space", cx);
        });
        assert_eq!(
            scripted.writes().len(),
            before,
            "keyboard and text input must be blocked while the paste confirmation is open"
        );
        assert!(panel.read_with(vcx, |panel, _| panel.pending_paste.is_some()));

        vcx.update(|window, cx| window.press("escape", cx));
        assert!(
            panel.read_with(vcx, |panel, _| panel.pending_paste.is_none()),
            "Escape cancels the pending paste"
        );
        assert_eq!(scripted.writes().len(), before);
    }
}
