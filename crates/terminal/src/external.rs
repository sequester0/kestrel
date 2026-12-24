//! Launching prepared shell sessions in external terminal emulators.

use kestrel_core::{CoreError, CoreResult};

use crate::session_dir::remove_session_dir;
use crate::shell::PreparedShell;

/// Launches a prepared session in an external terminal window.
pub trait ExternalTerminalLauncher: Send + Sync {
    /// Opens `prepared` in a new terminal window.
    fn launch(&self, prepared: &PreparedShell) -> CoreResult<()>;
}

/// Platform default external terminal launcher.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemExternalLauncher;

impl SystemExternalLauncher {
    /// Creates a system launcher.
    pub fn new() -> Self {
        Self
    }
}

impl ExternalTerminalLauncher for SystemExternalLauncher {
    fn launch(&self, prepared: &PreparedShell) -> CoreResult<()> {
        launch_platform(prepared)
    }
}

#[cfg(windows)]
fn launch_platform(prepared: &PreparedShell) -> CoreResult<()> {
    launch_windows(prepared)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn launch_platform(prepared: &PreparedShell) -> CoreResult<()> {
    launch_linux(prepared, std::env::var_os("PATH").as_deref())
}

#[cfg(target_os = "macos")]
fn launch_platform(prepared: &PreparedShell) -> CoreResult<()> {
    launch_macos(prepared)
}

#[cfg(not(any(unix, windows)))]
fn launch_platform(prepared: &PreparedShell) -> CoreResult<()> {
    let _ = prepared;
    Err(CoreError::Unsupported(
        "external terminals are not supported on this platform",
    ))
}

#[cfg(windows)]
fn escape_wt_arg(arg: &str) -> String {
    arg.replace(';', "\\;")
}

#[cfg(windows)]
fn launch_windows(prepared: &PreparedShell) -> CoreResult<()> {
    use std::process::Command;

    let mut args = vec![
        "-w".to_string(),
        "-1".to_string(),
        "new-tab".to_string(),
        "--title".to_string(),
        prepared.spec.title.clone(),
        "--suppressApplicationTitle".to_string(),
        prepared.spec.program.to_string_lossy().to_string(),
    ];
    args.extend(prepared.spec.args.iter().cloned());
    let args: Vec<String> = args.iter().map(|arg| escape_wt_arg(arg)).collect();

    let mut command = Command::new("wt.exe");
    command.args(&args);
    if let Some(cwd) = &prepared.spec.cwd {
        command.current_dir(cwd);
    }
    for (key, value) in &prepared.spec.env {
        command.env(key, value);
    }

    match command.spawn() {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => spawn_powershell_direct(prepared),
        Err(err) => {
            let _ = remove_session_dir(&prepared.session_dir);
            Err(CoreError::Connection(format!(
                "failed to launch Windows Terminal: {err}"
            )))
        }
    }
}

#[cfg(windows)]
fn spawn_powershell_direct(prepared: &PreparedShell) -> CoreResult<()> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

    let mut command = Command::new(&prepared.spec.program);
    command.args(&prepared.spec.args);
    if let Some(cwd) = &prepared.spec.cwd {
        command.current_dir(cwd);
    }
    for (key, value) in &prepared.spec.env {
        command.env(key, value);
    }
    command.creation_flags(CREATE_NEW_CONSOLE);
    match command.spawn() {
        Ok(_) => Ok(()),
        Err(err) => {
            let _ = remove_session_dir(&prepared.session_dir);
            Err(CoreError::Connection(format!(
                "failed to launch PowerShell: {err}"
            )))
        }
    }
}

/// Terminal emulators tried on Linux, in order.
#[cfg(all(unix, not(target_os = "macos")))]
const LINUX_TERMINALS: &[&str] = &[
    "x-terminal-emulator",
    "kitty",
    "gnome-terminal",
    "konsole",
    "xterm",
];

#[cfg(all(unix, not(target_os = "macos")))]
fn launch_linux(prepared: &PreparedShell, path_var: Option<&std::ffi::OsStr>) -> CoreResult<()> {
    use std::process::{Command, Stdio};

    let script = prepared
        .launch_script
        .clone()
        .unwrap_or_else(|| prepared.session_dir.join(crate::shell::LAUNCH_SH_FILE));

    for terminal in LINUX_TERMINALS {
        let Some(path) = crate::shell::find_in_path(terminal, path_var) else {
            continue;
        };
        let mut command = Command::new(path);
        match *terminal {
            "kitty" => {
                command.arg("/bin/sh").arg(&script);
            }
            "gnome-terminal" => {
                command.arg("--").arg("/bin/sh").arg(&script);
            }
            _ => {
                command.arg("-e").arg("/bin/sh").arg(&script);
            }
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if command.spawn().is_ok() {
            return Ok(());
        }
    }

    let _ = remove_session_dir(&prepared.session_dir);
    Err(CoreError::Connection(format!(
        "no supported terminal emulator could be launched (tried: {})",
        LINUX_TERMINALS.join(", ")
    )))
}

#[cfg(target_os = "macos")]
fn launch_macos(prepared: &PreparedShell) -> CoreResult<()> {
    use std::process::Command;

    let script = prepared
        .launch_script
        .clone()
        .unwrap_or_else(|| prepared.session_dir.join(crate::shell::LAUNCH_COMMAND_FILE));
    let status = Command::new("open")
        .arg("-a")
        .arg("Terminal")
        .arg(&script)
        .status();
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => {
            let _ = remove_session_dir(&prepared.session_dir);
            Err(CoreError::Connection(format!(
                "`open -a Terminal` failed with status {status}"
            )))
        }
        Err(err) => {
            let _ = remove_session_dir(&prepared.session_dir);
            Err(CoreError::Connection(format!(
                "failed to launch Terminal.app: {err}"
            )))
        }
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use kestrel_core::ShellContext;

    use super::*;
    use crate::shell::{ShellMode, prepare_shell_in};

    fn prepared(root: &Path) -> PreparedShell {
        prepare_shell_in(
            root,
            "conn",
            &ShellContext {
                kubeconfig: "{}".to_string(),
                context: "ctx".to_string(),
                namespace: "default".to_string(),
                warnings: Vec::new(),
            },
            Some(Path::new("/bin/bash")),
            ShellMode::External,
        )
        .expect("prepared")
    }

    #[test]
    fn launch_linux_runs_candidate_with_sh_and_launch_script() {
        let root = tempfile::tempdir().expect("temp root");
        let bins = tempfile::tempdir().expect("bin root");
        let capture = bins.path().join("captured");
        let capture_tmp = bins.path().join("captured.tmp");
        let kitty = bins.path().join("kitty");
        fs::write(
            &kitty,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}' && mv '{}' '{}'\n",
                capture_tmp.display(),
                capture_tmp.display(),
                capture.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&kitty, fs::Permissions::from_mode(0o755)).unwrap();

        let mut prepared = prepared(root.path());
        let script = prepared.launch_script.clone().expect("launch script");
        let path = std::env::join_paths([bins.path().to_string_lossy().as_ref()])
            .unwrap()
            .to_string_lossy()
            .to_string();
        launch_linux(&prepared, Some(std::ffi::OsStr::new(&path))).expect("launch");

        for _ in 0..100 {
            if capture.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let captured = fs::read_to_string(&capture).expect("capture");
        let lines: Vec<&str> = captured.lines().collect();
        assert_eq!(lines, vec!["/bin/sh", script.to_str().unwrap()]);
        prepared.cleanup();
    }

    #[test]
    fn launch_linux_deletes_session_dir_when_no_terminal_is_found() {
        let root = tempfile::tempdir().expect("temp root");
        let mut prepared = prepared(root.path());
        let session_dir = prepared.session_dir.clone();
        assert!(session_dir.exists());

        let err = launch_linux(&prepared, Some(std::ffi::OsStr::new("/nonexistent-bin")))
            .expect_err("no terminal must fail");
        let message = err.to_string();
        for terminal in LINUX_TERMINALS {
            assert!(message.contains(terminal), "{message}");
        }
        assert!(
            !session_dir.exists(),
            "failed launch must clean the session dir"
        );
        prepared.cleanup();
    }
}
