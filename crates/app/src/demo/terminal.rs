//! In-map demo terminal backend that simulates a tiny interactive `kubectl` shell.
//!
//! Input is edited line-by-line and echoed into a real [`alacritty_terminal::term::Term`] using
//! the same ANSI/VTE parser as the embedded PTY backend, so the GPUI terminal panel exercises its
//! real rendering path without spawning a shell or touching a cluster.

use std::sync::{Arc, Mutex, MutexGuard};

use kestrel_core::CoreResult;
use kestrel_terminal::alacritty_terminal::event::{Event, EventListener, WindowSize};
use kestrel_terminal::alacritty_terminal::sync::FairMutex;
use kestrel_terminal::alacritty_terminal::term::{Config, Osc52, Term};
use kestrel_terminal::alacritty_terminal::vte::ansi::Processor;
use kestrel_terminal::{
    EventSink, SessionLease, ShellSpec, TermHandle, TerminalBackend, TerminalListener,
    TerminalSession, TerminalSize,
};

/// Name reported by `kubectl config current-context` in the demo cluster.
pub const DEMO_CONTEXT: &str = "prod-cluster";

const CLEAR_SCREEN: &str = "\x1b[2J\x1b[H";

const HELP_TEXT: &str = concat!(
    "Demo kubectl commands:\r\n",
    "  kubectl get pods [-n <namespace>]  list demo pods\r\n",
    "  kubectl get ns                    list namespaces\r\n",
    "  kubectl get svc [-n <namespace>]  list services\r\n",
    "  kubectl config current-context    show the active context\r\n",
    "  help                              show this help\r\n",
    "  clear                             clear the screen\r\n",
);

/// In-process terminal backend for `KESTREL_DEMO=1`.
#[derive(Debug, Default, Clone, Copy)]
pub struct DemoTerminalBackend;

impl DemoTerminalBackend {
    /// Creates a demo terminal backend.
    pub fn new() -> Self {
        Self
    }
}

struct DemoState {
    term: TermHandle,
    listener: TerminalListener,
    processor: Processor,
    input: String,
    namespace: String,
}

impl DemoState {
    fn prompt(&self) -> String {
        format!(
            "\x1b[32m{DEMO_CONTEXT}\x1b[0m:\x1b[34m{}\x1b[0m$ ",
            self.namespace
        )
    }

    fn process_input(&mut self, data: &[u8], output: &mut Vec<u8>) {
        let text = String::from_utf8_lossy(data);
        let mut chars = text.chars().peekable();
        let mut skip_lf = false;
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                // Skip CSI/SS3 escape sequences (including bracketed paste markers); printable
                // payload between the markers remains in the line editor.
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() || next == '~' {
                        break;
                    }
                }
                continue;
            }
            if ch == '\n' && skip_lf {
                skip_lf = false;
                continue;
            }
            skip_lf = false;
            match ch {
                '\r' | '\n' => {
                    skip_lf = ch == '\r';
                    output.extend_from_slice(b"\r\n");
                    let line = std::mem::take(&mut self.input);
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        let result = self.execute_command(trimmed);
                        if result == CLEAR_SCREEN {
                            output.extend_from_slice(CLEAR_SCREEN.as_bytes());
                        } else {
                            output.extend_from_slice(result.as_bytes());
                        }
                    }
                    output.extend_from_slice(self.prompt().as_bytes());
                }
                '\x03' => {
                    self.input.clear();
                    output.extend_from_slice(b"^C\r\n");
                    output.extend_from_slice(self.prompt().as_bytes());
                }
                '\x0c' => {
                    output.extend_from_slice(CLEAR_SCREEN.as_bytes());
                    output.extend_from_slice(self.prompt().as_bytes());
                    output.extend_from_slice(self.input.as_bytes());
                }
                '\x7f' | '\x08' => {
                    if self.input.pop().is_some() {
                        output.extend_from_slice(b"\x08 \x08");
                    }
                }
                ch if ch.is_control() => {}
                ch => {
                    self.input.push(ch);
                    let mut buffer = [0u8; 4];
                    output.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
                }
            }
        }
    }

    fn execute_command(&self, line: &str) -> String {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.is_empty() {
            return String::new();
        }
        match tokens[0] {
            "help" => HELP_TEXT.to_string(),
            "clear" => CLEAR_SCREEN.to_string(),
            "kubectl" => self.execute_kubectl(&tokens[1..]),
            other => format!(
                "demo: command not found: {other}\r\nType `help` for the available demo commands.\r\n"
            ),
        }
    }

    fn execute_kubectl(&self, args: &[&str]) -> String {
        let Some(&verb) = args.first() else {
            return "demo kubectl: try `kubectl get pods`, `kubectl get ns`, `kubectl get svc` or \
                    `kubectl config current-context`.\r\n"
                .to_string();
        };
        match verb {
            "get" => {
                let Some(&resource) = args.get(1) else {
                    return "error: You must specify the type of resource to get.\r\n".to_string();
                };
                let rest = &args[2..];
                match resource {
                    "pods" | "pod" | "po" => self.demo_pods(rest),
                    "namespaces" | "namespace" | "ns" => demo_namespaces(),
                    "services" | "service" | "svc" => self.demo_services(rest),
                    other => format!(
                        "demo kubectl: `get {other}` is not simulated. Try pods, ns, svc or help.\r\n"
                    ),
                }
            }
            "config" if args.get(1) == Some(&"current-context") => {
                format!("{DEMO_CONTEXT}\r\n")
            }
            _ => format!(
                "demo kubectl: `{}` is not simulated. Try `help` for supported commands.\r\n",
                args.join(" ")
            ),
        }
    }

    fn demo_pods(&self, args: &[&str]) -> String {
        let (namespace, all) = parse_namespace(args, &self.namespace);
        let payments = [
            ("api-7d9f8c-x2k9p", "1/1", "Running", "0", "2d"),
            ("worker-5b4c9d-m8n2q", "0/1", "CrashLoopBackOff", "7", "2d"),
            ("billing-sync-9a1e", "0/1", "Pending", "0", "4m"),
        ];
        let default = [("web-6f7b8c9d4-h4l2m", "1/1", "Running", "0", "5d")];
        let mut output = String::from("NAME\tREADY\tSTATUS\tRESTARTS\tAGE\r\n");
        let mut push_rows = |rows: &[(&str, &str, &str, &str, &str)]| {
            for (name, ready, status, restarts, age) in rows {
                output.push_str(&format!("{name}\t{ready}\t{status}\t{restarts}\t{age}\r\n"));
            }
        };
        if all {
            push_rows(&payments);
            push_rows(&default);
        } else {
            match namespace.as_str() {
                "payments" => push_rows(&payments),
                "default" => push_rows(&default),
                _ => {
                    return format!("No resources found in {namespace} namespace.\r\n");
                }
            }
        }
        output
    }

    fn demo_services(&self, args: &[&str]) -> String {
        let (namespace, all) = parse_namespace(args, &self.namespace);
        let mut output = String::from("NAME\tTYPE\tCLUSTER-IP\tPORT(S)\tAGE\r\n");
        let mut push_rows = |rows: &[(&str, &str, &str, &str, &str)]| {
            for (name, kind, ip, ports, age) in rows {
                output.push_str(&format!("{name}\t{kind}\t{ip}\t{ports}\t{age}\r\n"));
            }
        };
        let payments = [
            ("api", "ClusterIP", "10.96.14.8", "80/TCP", "12d"),
            ("billing-sync", "ClusterIP", "10.96.22.41", "9090/TCP", "4m"),
        ];
        let default = [("kubernetes", "ClusterIP", "10.96.0.1", "443/TCP", "40d")];
        if all {
            push_rows(&payments);
            push_rows(&default);
        } else {
            match namespace.as_str() {
                "payments" => push_rows(&payments),
                "default" => push_rows(&default),
                _ => return format!("No resources found in {namespace} namespace.\r\n"),
            }
        }
        output
    }
}

fn demo_namespaces() -> String {
    "NAME\tSTATUS\tAGE\r\n\
     payments\tActive\t12d\r\n\
     default\tActive\t40d\r\n\
     kube-system\tActive\t40d\r\n"
        .to_string()
}

fn parse_namespace(args: &[&str], default: &str) -> (String, bool) {
    let mut namespace = default.to_string();
    let mut all = false;
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "-n" | "--namespace" => {
                if let Some(value) = args.get(index + 1) {
                    namespace = (*value).to_string();
                    index += 1;
                }
            }
            "-A" | "--all-namespaces" => all = true,
            _ => {}
        }
        index += 1;
    }
    (namespace, all)
}

fn namespace_from_spec(spec: &ShellSpec) -> String {
    if let Some(start) = spec.title.find("(ns: ")
        && let Some(end) = spec.title[start + 5..].find(')')
    {
        let namespace = spec.title[start + 5..start + 5 + end].trim();
        if !namespace.is_empty() {
            return namespace.to_string();
        }
    }
    "payments".to_string()
}

/// Demo terminal session holding the simulated line editor and terminal grid.
struct DemoSession {
    state: Arc<Mutex<DemoState>>,
    term: TermHandle,
    lease: Mutex<Option<SessionLease>>,
}

impl DemoSession {
    fn feed(&self, bytes: &[u8]) {
        let (term, mut processor, listener) = {
            let mut state = lock(&self.state);
            (
                state.term.clone(),
                std::mem::take(&mut state.processor),
                state.listener.clone(),
            )
        };
        {
            let mut term_guard = term.lock();
            processor.advance(&mut *term_guard, bytes);
        }
        let mut state = lock(&self.state);
        state.processor = processor;
        listener.send_event(Event::Wakeup);
    }
}

impl TerminalSession for DemoSession {
    fn term(&self) -> TermHandle {
        self.term.clone()
    }

    fn write(&self, data: &[u8]) -> CoreResult<()> {
        if data.is_empty() {
            return Ok(());
        }
        let output = {
            let mut state = lock(&self.state);
            let mut output = Vec::new();
            state.process_input(data, &mut output);
            output
        };
        if !output.is_empty() {
            self.feed(&output);
        }
        Ok(())
    }

    fn resize(&self, size: TerminalSize) -> CoreResult<()> {
        let size = size.clamped();
        let (term, listener) = {
            let state = lock(&self.state);
            (state.term.clone(), state.listener.clone())
        };
        {
            let mut guard = term.lock();
            guard.resize(size);
        }
        listener.set_window_size(WindowSize {
            num_lines: size.rows,
            num_cols: size.cols,
            cell_width: size.cell_width,
            cell_height: size.cell_height,
        });
        Ok(())
    }

    fn shutdown(&self) -> CoreResult<()> {
        let lease = self.lease.lock().ok().and_then(|mut guard| guard.take());
        if let Some(mut lease) = lease {
            lease.cleanup()?;
        }
        Ok(())
    }
}

impl TerminalBackend for DemoTerminalBackend {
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
        listener.set_window_size(WindowSize {
            num_lines: size.rows,
            num_cols: size.cols,
            cell_width: size.cell_width,
            cell_height: size.cell_height,
        });
        let _ = listener.writer_slot().set(Arc::new(|_| {}));
        let term = Arc::new(FairMutex::new(Term::new(
            Config {
                osc52: Osc52::Disabled,
                ..Config::default()
            },
            &size,
            listener.clone(),
        )));
        let namespace = namespace_from_spec(&spec);
        let state = Arc::new(Mutex::new(DemoState {
            term: term.clone(),
            listener,
            processor: Processor::default(),
            input: String::new(),
            namespace: namespace.clone(),
        }));
        let session = DemoSession {
            state,
            term,
            lease: Mutex::new(spec.lease),
        };
        let banner = format!(
            "Kestrel demo shell — simulated kubectl (no cluster connected)\r\n\
             Type `help` for the available demo commands.\r\n\
             \x1b[32m{DEMO_CONTEXT}\x1b[0m:\x1b[34m{namespace}\x1b[0m$ "
        );
        session.feed(banner.as_bytes());
        Ok(Box::new(session))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_terminal::alacritty_terminal::grid::Dimensions;
    use kestrel_terminal::alacritty_terminal::index::{Column, Line};
    use kestrel_terminal::alacritty_terminal::term::TermMode;
    use kestrel_terminal::{ShellSpec, TerminalEvent};

    fn spawn_demo() -> (DemoTerminalBackend, Box<dyn TerminalSession>) {
        let backend = DemoTerminalBackend::new();
        let session = backend
            .spawn(
                ShellSpec {
                    title: "Kestrel · demo › prod-cluster (ns: payments)".to_string(),
                    ..ShellSpec::default()
                },
                TerminalSize::new(80, 24, 8, 16),
                Arc::new(|_: TerminalEvent| {}),
            )
            .expect("demo spawn");
        (backend, session)
    }

    fn screen_text(session: &dyn TerminalSession) -> String {
        let term = session.term();
        let term = term.lock();
        let rows = term.screen_lines();
        let cols = term.columns();
        let mut output = String::new();
        for row in 0..rows {
            let mut line = String::new();
            for col in 0..cols {
                let cell = &term.grid()[Line(row as i32)][Column(col)];
                if cell.c != '\0' {
                    line.push(cell.c);
                }
            }
            output.push_str(line.trim_end());
            output.push('\n');
        }
        output
    }

    fn send(session: &dyn TerminalSession, command: &str) {
        session.write(command.as_bytes()).expect("write command");
        session.write(b"\r").expect("write enter");
    }

    #[test]
    fn demo_backend_is_simulated_and_answers_kubectl_get_pods() {
        let (backend, session) = spawn_demo();
        assert!(backend.simulated());
        send(session.as_ref(), "kubectl get pods");
        let text = screen_text(session.as_ref());
        assert!(text.contains("api-7d9f8c-x2k9p"), "{text}");
        assert!(text.contains("worker-5b4c9d-m8n2q"), "{text}");
        assert!(text.contains("CrashLoopBackOff"), "{text}");

        send(session.as_ref(), "kubectl get pods -n default");
        let text = screen_text(session.as_ref());
        assert!(text.contains("web-6f7b8c9d4-h4l2m"), "{text}");
    }

    #[test]
    fn demo_backend_answers_namespaces_services_help_and_clear() {
        let (_, session) = spawn_demo();
        send(session.as_ref(), "kubectl get ns");
        let text = screen_text(session.as_ref());
        assert!(text.contains("payments"), "{text}");
        assert!(text.contains("kube-system"), "{text}");

        send(session.as_ref(), "kubectl get svc");
        let text = screen_text(session.as_ref());
        assert!(text.contains("10.96.14.8"), "{text}");
        assert!(text.contains("billing-sync"), "{text}");

        send(session.as_ref(), "help");
        let text = screen_text(session.as_ref());
        assert!(text.contains("Demo kubectl commands"), "{text}");

        send(session.as_ref(), "clear");
        let text = screen_text(session.as_ref());
        assert!(!text.contains("Demo kubectl commands"), "{text}");
        assert!(text.contains("prod-cluster"), "{text}");
    }

    #[test]
    fn demo_backend_handles_backspace_ctrl_c_ctrl_l_and_unknown_commands() {
        let (_, session) = spawn_demo();
        session
            .write("kubectl get podx\x7fs".as_bytes())
            .expect("edited write");
        session.write(b"\r").expect("enter");
        let text = screen_text(session.as_ref());
        assert!(text.contains("api-7d9f8c-x2k9p"), "{text}");

        session.write(b"partial").expect("partial");
        session.write(b"\x03").expect("ctrl-c");
        let text = screen_text(session.as_ref());
        assert!(text.contains("^C"), "{text}");

        session.write(b"unknown-cmd").expect("unknown");
        session.write(b"\r").expect("enter");
        let text = screen_text(session.as_ref());
        assert!(text.contains("command not found"), "{text}");

        session.write(b"\x0c").expect("ctrl-l");
        let text = screen_text(session.as_ref());
        assert!(!text.contains("command not found"), "{text}");
    }

    #[test]
    fn demo_backend_accepts_turkish_utf8_and_keeps_terminal_usable() {
        let (_, session) = spawn_demo();
        send(session.as_ref(), "kubectl get ns");
        session.write("ğşıİ".as_bytes()).expect("utf8 write");
        session.write(b"\x7f\x7f\x7f").expect("erase utf8");
        session.write(b"\r").expect("enter");
        let term = session.term();
        assert!(term.lock().mode().contains(TermMode::SHOW_CURSOR));
    }
}
