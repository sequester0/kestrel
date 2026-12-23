//! Terminal emulation backends: a real PTY backend and an in-memory scripted backend.
//!
//! Both backends feed output through a real [`alacritty_terminal::term::Term`] configured with
//! [`Osc52::Disabled`]. The event listener never locks the terminal inside `send_event`; PTY
//! replies (device status reports, color and size queries) are written directly through a lock-free
//! channel or writer slot so the parser can always answer escape-sequence queries.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg, State};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Osc52, Term};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{Processor, Rgb};
use kestrel_core::{CoreError, CoreResult};
use parking_lot::Mutex;

use crate::session_dir::SessionLease;
use crate::shell::ShellSpec;

/// The terminal handle shared between a backend session and its renderer.
pub type TermHandle = Arc<FairMutex<Term<TerminalListener>>>;

/// Callback that receives PTY-bound bytes emitted by the terminal (queries and replies).
pub type PtyWriter = Arc<dyn Fn(&str) + Send + Sync>;

/// Terminal geometry in cells and cell pixel size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TerminalSize {
    /// Number of columns (clamped to at least 2).
    pub cols: u16,
    /// Number of rows (clamped to at least 1).
    pub rows: u16,
    /// Cell width in pixels.
    pub cell_width: u16,
    /// Cell height in pixels.
    pub cell_height: u16,
}

impl TerminalSize {
    /// Minimum supported columns.
    pub const MIN_COLS: u16 = 2;
    /// Minimum supported rows.
    pub const MIN_ROWS: u16 = 1;

    /// Creates a size clamped to the minimum supported geometry.
    pub fn new(cols: u16, rows: u16, cell_width: u16, cell_height: u16) -> Self {
        Self {
            cols,
            rows,
            cell_width,
            cell_height,
        }
        .clamped()
    }

    /// Clamps columns and rows to the minimum supported geometry.
    pub fn clamped(self) -> Self {
        Self {
            cols: self.cols.max(Self::MIN_COLS),
            rows: self.rows.max(Self::MIN_ROWS),
            cell_width: self.cell_width,
            cell_height: self.cell_height,
        }
    }

    fn window_size(self) -> WindowSize {
        let size = self.clamped();
        WindowSize {
            num_lines: size.rows,
            num_cols: size.cols,
            cell_width: size.cell_width,
            cell_height: size.cell_height,
        }
    }
}

impl Dimensions for TerminalSize {
    fn total_lines(&self) -> usize {
        self.rows.max(Self::MIN_ROWS) as usize
    }

    fn screen_lines(&self) -> usize {
        self.rows.max(Self::MIN_ROWS) as usize
    }

    fn columns(&self) -> usize {
        self.cols.max(Self::MIN_COLS) as usize
    }
}

/// Events delivered to the UI through an [`EventSink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalEvent {
    /// Terminal content changed; the renderer should repaint and reset damage.
    Wakeup,
    /// The shell exited with an optional exit code.
    Exited(Option<i32>),
}

/// Callback invoked by [`TerminalListener`] on terminal events.
pub type EventSink = Arc<dyn Fn(TerminalEvent) + Send + Sync>;

/// `EventListener` that forwards terminal events without ever locking the terminal.
#[derive(Clone)]
pub struct TerminalListener {
    events: EventSink,
    wakeup_pending: Arc<AtomicBool>,
    exited_notified: Arc<AtomicBool>,
    writer: Arc<OnceLock<PtyWriter>>,
    window_size: Arc<Mutex<WindowSize>>,
}

impl TerminalListener {
    /// Creates a listener delivering events to `events`.
    pub fn new(events: EventSink) -> Self {
        Self {
            events,
            wakeup_pending: Arc::new(AtomicBool::new(false)),
            exited_notified: Arc::new(AtomicBool::new(false)),
            writer: Arc::new(OnceLock::new()),
            window_size: Arc::new(Mutex::new(WindowSize {
                num_lines: 24,
                num_cols: 80,
                cell_width: 0,
                cell_height: 0,
            })),
        }
    }

    /// Returns the slot used to install the PTY writer once the event loop exists.
    pub fn writer_slot(&self) -> Arc<OnceLock<PtyWriter>> {
        self.writer.clone()
    }

    /// Installs the PTY writer, if none has been installed yet.
    pub fn set_writer(&self, writer: PtyWriter) {
        let _ = self.writer.set(writer);
    }

    /// Updates the cached window size used to answer pixel-size queries.
    pub fn set_window_size(&self, size: WindowSize) {
        *self.window_size.lock() = size;
    }

    fn write_reply(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(writer) = self.writer.get() {
            writer(text);
        }
    }
}

/// Default xterm-style palette used to answer color queries when no UI palette is available.
fn default_color(index: usize) -> Rgb {
    const ANSI: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (205, 49, 49),
        (13, 188, 121),
        (229, 229, 16),
        (36, 114, 200),
        (188, 63, 188),
        (17, 168, 205),
        (229, 229, 229),
        (102, 102, 102),
        (241, 76, 76),
        (35, 209, 139),
        (245, 245, 67),
        (59, 142, 234),
        (214, 112, 214),
        (41, 184, 219),
        (255, 255, 255),
    ];
    match index {
        0..=15 => {
            let (r, g, b) = ANSI[index];
            Rgb { r, g, b }
        }
        16..=231 => {
            let offset = index - 16;
            let levels = [0u8, 95, 135, 175, 215, 255];
            Rgb {
                r: levels[offset / 36],
                g: levels[(offset / 6) % 6],
                b: levels[offset % 6],
            }
        }
        _ => {
            let gray = 8u16 + (index.min(255) - 232) as u16 * 10;
            let gray = gray.min(255) as u8;
            Rgb {
                r: gray,
                g: gray,
                b: gray,
            }
        }
    }
}

impl EventListener for TerminalListener {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(text) => self.write_reply(&text),
            Event::ColorRequest(index, formatter) => {
                let reply = formatter(default_color(index));
                self.write_reply(&reply);
            }
            Event::TextAreaSizeRequest(formatter) => {
                let size = *self.window_size.lock();
                let reply = formatter(size);
                self.write_reply(&reply);
            }
            Event::Wakeup => {
                if !self.wakeup_pending.swap(true, Ordering::AcqRel) {
                    (self.events)(TerminalEvent::Wakeup);
                    self.wakeup_pending.store(false, Ordering::Release);
                }
            }
            Event::Exit => {
                if !self.exited_notified.swap(true, Ordering::AcqRel) {
                    (self.events)(TerminalEvent::Exited(None));
                }
            }
            Event::ChildExit(status) => {
                if !self.exited_notified.swap(true, Ordering::AcqRel) {
                    (self.events)(TerminalEvent::Exited(status.code()));
                }
            }
            // Title updates, bells, clipboard and cursor UI hints are ignored.
            Event::Title(_)
            | Event::ResetTitle
            | Event::Bell
            | Event::MouseCursorDirty
            | Event::CursorBlinkingChange
            | Event::ClipboardStore(_, _)
            | Event::ClipboardLoad(_, _) => {}
        }
    }
}

/// Factory for terminal sessions.
pub trait TerminalBackend: Send + Sync {
    /// Whether this backend is an in-memory simulation for tests.
    fn simulated(&self) -> bool;

    /// Spawns a terminal session for `spec` at `size`, reporting events to `events`.
    fn spawn(
        &self,
        spec: ShellSpec,
        size: TerminalSize,
        events: EventSink,
    ) -> CoreResult<Box<dyn TerminalSession>>;
}

/// A live terminal session.
pub trait TerminalSession: Send + Sync {
    /// Shared terminal state for rendering and reading modes.
    fn term(&self) -> TermHandle;

    /// Writes input bytes to the PTY / session.
    fn write(&self, data: &[u8]) -> CoreResult<()>;

    /// Resizes the terminal and PTY.
    fn resize(&self, size: TerminalSize) -> CoreResult<()>;

    /// Stops the session, joins its event loop and cleans up its session directory.
    fn shutdown(&self) -> CoreResult<()>;
}

fn term_config() -> Config {
    Config {
        osc52: Osc52::Disabled,
        ..Config::default()
    }
}

/// Real PTY backend powered by `alacritty_terminal`.
#[derive(Debug, Default, Clone, Copy)]
pub struct PtyBackend;

impl PtyBackend {
    /// Creates a PTY backend.
    pub fn new() -> Self {
        Self
    }
}

type PtyThread = JoinHandle<(EventLoop<tty::Pty, TerminalListener>, State)>;

struct PtySession {
    term: TermHandle,
    listener: TerminalListener,
    sender: EventLoopSender,
    join: Mutex<Option<PtyThread>>,
    lease: Mutex<Option<SessionLease>>,
}

impl PtySession {
    fn shutdown_inner(&self) -> CoreResult<()> {
        let _ = self.sender.send(Msg::Shutdown);
        let handle = self.join.lock().take();
        if let Some(handle) = handle
            && handle.join().is_err()
        {
            return Err(CoreError::Internal(
                "terminal event loop thread panicked".to_string(),
            ));
        }
        let lease = self.lease.lock().take();
        if let Some(mut lease) = lease {
            lease.cleanup()?;
        }
        Ok(())
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.shutdown_inner();
    }
}

impl TerminalSession for PtySession {
    fn term(&self) -> TermHandle {
        self.term.clone()
    }

    fn write(&self, data: &[u8]) -> CoreResult<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.sender
            .send(Msg::Input(Cow::Owned(data.to_vec())))
            .map_err(|err| CoreError::Connection(format!("terminal is closed: {err}")))
    }

    fn resize(&self, size: TerminalSize) -> CoreResult<()> {
        let size = size.clamped();
        {
            let mut term = self.term.lock();
            term.resize(size);
        }
        self.listener.set_window_size(size.window_size());
        self.sender
            .send(Msg::Resize(size.window_size()))
            .map_err(|err| CoreError::Connection(format!("terminal is closed: {err}")))
    }

    fn shutdown(&self) -> CoreResult<()> {
        self.shutdown_inner()
    }
}

impl TerminalBackend for PtyBackend {
    fn simulated(&self) -> bool {
        false
    }

    fn spawn(
        &self,
        spec: ShellSpec,
        size: TerminalSize,
        events: EventSink,
    ) -> CoreResult<Box<dyn TerminalSession>> {
        let size = size.clamped();

        let mut env = HashMap::new();
        env.insert("TERM".to_string(), "xterm-256color".to_string());
        env.insert("COLORTERM".to_string(), "truecolor".to_string());
        for (key, value) in &spec.env {
            env.insert(key.clone(), value.clone());
        }

        #[cfg(windows)]
        let program = format!("\"{}\"", spec.program.display());
        #[cfg(not(windows))]
        let program = spec.program.to_string_lossy().to_string();

        let shell = tty::Shell::new(program, spec.args.clone());
        let options = tty::Options {
            shell: Some(shell),
            working_directory: spec.cwd.clone(),
            drain_on_exit: true,
            env,
            #[cfg(target_os = "windows")]
            escape_args: true,
        };

        let pty = tty::new(&options, size.window_size(), 0)?;

        let listener = TerminalListener::new(events);
        listener.set_window_size(size.window_size());
        let writer_slot = listener.writer_slot();
        let term = Arc::new(FairMutex::new(Term::new(
            term_config(),
            &size,
            listener.clone(),
        )));
        let event_loop = EventLoop::new(term.clone(), listener.clone(), pty, true, false)?;
        let sender = event_loop.channel();
        let reply_sender = sender.clone();
        let _ = writer_slot.set(Arc::new(move |text: &str| {
            if !text.is_empty() {
                let _ = reply_sender.send(Msg::Input(Cow::Owned(text.as_bytes().to_vec())));
            }
        }));
        let join = event_loop.spawn();

        Ok(Box::new(PtySession {
            term,
            listener,
            sender,
            join: Mutex::new(Some(join)),
            lease: Mutex::new(spec.lease),
        }))
    }
}

struct ScriptedState {
    writes: Vec<Vec<u8>>,
    resizes: Vec<TerminalSize>,
    term: Option<TermHandle>,
    processor: Processor,
}

/// In-memory backend that records input/resizes and feeds scripted bytes into a real `Term`.
pub struct ScriptedBackend {
    state: Arc<Mutex<ScriptedState>>,
}

impl ScriptedBackend {
    /// Creates an empty scripted backend.
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ScriptedState {
                writes: Vec::new(),
                resizes: Vec::new(),
                term: None,
                processor: Processor::default(),
            })),
        }
    }

    /// Returns all recorded writes: user input and automatic terminal replies.
    pub fn writes(&self) -> Vec<Vec<u8>> {
        self.state.lock().writes.clone()
    }

    /// Returns all recorded resize requests (already clamped).
    pub fn resizes(&self) -> Vec<TerminalSize> {
        self.state.lock().resizes.clone()
    }

    /// Returns the spawned terminal handle, when a session has been spawned.
    pub fn term(&self) -> Option<TermHandle> {
        self.state.lock().term.clone()
    }

    /// Feeds output bytes through the real terminal parser, updating the grid and modes.
    pub fn feed(&self, bytes: &[u8]) {
        let (term, mut processor) = {
            let mut state = self.state.lock();
            let Some(term) = state.term.clone() else {
                return;
            };
            (term, std::mem::take(&mut state.processor))
        };
        {
            let mut term = term.lock();
            processor.advance(&mut *term, bytes);
        }
        let mut state = self.state.lock();
        state.processor = processor;
    }
}

impl Default for ScriptedBackend {
    fn default() -> Self {
        Self::new()
    }
}

struct ScriptedSession {
    state: Arc<Mutex<ScriptedState>>,
    term: TermHandle,
    listener: TerminalListener,
    lease: Mutex<Option<SessionLease>>,
}

impl TerminalSession for ScriptedSession {
    fn term(&self) -> TermHandle {
        self.term.clone()
    }

    fn write(&self, data: &[u8]) -> CoreResult<()> {
        if !data.is_empty() {
            self.state.lock().writes.push(data.to_vec());
        }
        Ok(())
    }

    fn resize(&self, size: TerminalSize) -> CoreResult<()> {
        let size = size.clamped();
        {
            let mut term = self.term.lock();
            term.resize(size);
        }
        self.listener.set_window_size(size.window_size());
        self.state.lock().resizes.push(size);
        Ok(())
    }

    fn shutdown(&self) -> CoreResult<()> {
        let lease = self.lease.lock().take();
        if let Some(mut lease) = lease {
            lease.cleanup()?;
        }
        Ok(())
    }
}

impl TerminalBackend for ScriptedBackend {
    fn simulated(&self) -> bool {
        true
    }

    fn spawn(
        &self,
        spec: ShellSpec,
        size: TerminalSize,
        events: EventSink,
    ) -> CoreResult<Box<dyn TerminalSession>> {
        let size = size.clamped();
        let listener = TerminalListener::new(events);
        listener.set_window_size(size.window_size());
        let writer_slot = listener.writer_slot();
        let record_state = self.state.clone();
        let _ = writer_slot.set(Arc::new(move |text: &str| {
            if !text.is_empty() {
                record_state.lock().writes.push(text.as_bytes().to_vec());
            }
        }));

        let term = Arc::new(FairMutex::new(Term::new(
            term_config(),
            &size,
            listener.clone(),
        )));
        {
            let mut state = self.state.lock();
            state.writes.clear();
            state.resizes.clear();
            state.processor = Processor::default();
            state.term = Some(term.clone());
        }

        Ok(Box::new(ScriptedSession {
            state: self.state.clone(),
            term,
            listener,
            lease: Mutex::new(spec.lease),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::term::TermMode;

    fn sink() -> (EventSink, Arc<Mutex<Vec<TerminalEvent>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let collector = events.clone();
        let sink: EventSink = Arc::new(move |event| collector.lock().push(event));
        (sink, events)
    }

    #[test]
    fn terminal_size_is_clamped_to_two_by_one() {
        assert_eq!(
            TerminalSize::new(0, 0, 8, 16),
            TerminalSize {
                cols: 2,
                rows: 1,
                cell_width: 8,
                cell_height: 16,
            }
        );
        assert_eq!(
            TerminalSize {
                cols: 0,
                rows: 0,
                cell_width: 0,
                cell_height: 0,
            }
            .clamped(),
            TerminalSize {
                cols: 2,
                rows: 1,
                cell_width: 0,
                cell_height: 0,
            }
        );
    }

    #[test]
    fn scripted_backend_records_writes_and_answers_cursor_position_query() {
        let backend = ScriptedBackend::new();
        let (events, _collected) = sink();
        let session = backend
            .spawn(
                ShellSpec::default(),
                TerminalSize::new(80, 24, 8, 16),
                events,
            )
            .expect("spawn");

        session.write(b"ls\r").expect("write");
        backend.feed(b"abc\x1b[6n");

        let writes = backend.writes();
        assert_eq!(writes[0], b"ls\r");
        assert!(
            writes.iter().any(|write| write == b"\x1b[1;4R"),
            "cursor position report must be written back, got {writes:?}"
        );
        let term = session.term();
        let term = term.lock();
        assert!(term.mode().contains(TermMode::SHOW_CURSOR));
        drop(term);

        session.shutdown().expect("shutdown");
    }

    #[test]
    fn scripted_backend_tracks_alt_screen_and_bracketed_paste_modes() {
        let backend = ScriptedBackend::new();
        let (events, _) = sink();
        let session = backend
            .spawn(
                ShellSpec::default(),
                TerminalSize::new(40, 10, 8, 16),
                events,
            )
            .expect("spawn");

        backend.feed(b"\x1b[?1049h");
        {
            let term = session.term();
            let term = term.lock();
            assert!(term.mode().contains(TermMode::ALT_SCREEN));
        }
        backend.feed(b"\x1b[?1049l\x1b[?2004h\x1b[?1h");
        {
            let term = session.term();
            let term = term.lock();
            assert!(!term.mode().contains(TermMode::ALT_SCREEN));
            assert!(term.mode().contains(TermMode::BRACKETED_PASTE));
            assert!(term.mode().contains(TermMode::APP_CURSOR));
        }
        session.shutdown().expect("shutdown");
    }

    #[test]
    fn scripted_backend_clamps_resizes_and_answers_size_and_color_queries() {
        let backend = ScriptedBackend::new();
        let (events, _) = sink();
        let session = backend
            .spawn(
                ShellSpec::default(),
                TerminalSize {
                    cols: 0,
                    rows: 0,
                    cell_width: 10,
                    cell_height: 20,
                },
                events,
            )
            .expect("spawn");

        {
            let term = session.term();
            let term = term.lock();
            assert_eq!(term.columns(), 2);
            assert_eq!(term.screen_lines(), 1);
        }

        session
            .resize(TerminalSize {
                cols: 0,
                rows: 0,
                cell_width: 10,
                cell_height: 20,
            })
            .expect("resize");
        assert_eq!(
            backend.resizes().last().copied(),
            Some(TerminalSize {
                cols: 2,
                rows: 1,
                cell_width: 10,
                cell_height: 20,
            })
        );
        {
            let term = session.term();
            let term = term.lock();
            assert_eq!(term.columns(), 2);
            assert_eq!(term.screen_lines(), 1);
        }

        session
            .resize(TerminalSize::new(80, 24, 10, 20))
            .expect("resize");
        backend.feed(b"\x1b[14t");
        backend.feed(b"\x1b]11;?\x07");
        let writes = backend.writes();
        assert!(
            writes.iter().any(|write| write == b"\x1b[4;480;800t"),
            "pixel size query must be answered, got {writes:?}"
        );
        assert!(
            writes
                .iter()
                .any(|write| write.starts_with(b"\x1b]11;rgb:")),
            "color query must be answered, got {writes:?}"
        );
        session.shutdown().expect("shutdown");
    }

    #[test]
    fn listener_emits_wakeup_and_exit_and_ignores_title() {
        use alacritty_terminal::event::Event;

        let (events, collected) = sink();
        let listener = TerminalListener::new(events);
        listener.send_event(Event::Title("ignored".to_string()));
        listener.send_event(Event::Wakeup);
        listener.send_event(Event::Exit);
        listener.send_event(Event::Exit);
        assert_eq!(
            *collected.lock(),
            vec![TerminalEvent::Wakeup, TerminalEvent::Exited(None)]
        );

        let (events, collected) = sink();
        let listener = TerminalListener::new(events);
        let writes = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured = writes.clone();
        listener.set_writer(Arc::new(move |text| captured.lock().push(text.to_string())));
        listener.send_event(Event::PtyWrite("\x1b[1;1R".to_string()));
        assert_eq!(*writes.lock(), vec!["\x1b[1;1R".to_string()]);
        assert!(collected.lock().is_empty());
    }
}
