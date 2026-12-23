//! Shell discovery, per-shell quoting and startup script generation.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use kestrel_core::{CoreResult, ShellContext};

use crate::session_dir::{CONFIG_FILE, LEASE_FILE, SessionDir, SessionLease, remove_session_dir};

/// PowerShell startup script name.
pub const INIT_PS1_FILE: &str = "init.ps1";
/// bash startup script name passed to `--rcfile`.
pub const BASHRC_FILE: &str = "bashrc";
/// zsh startup shim name (inside the session `ZDOTDIR`).
pub const ZSHRC_FILE: &str = ".zshrc";
/// Unix external launcher script name.
pub const LAUNCH_SH_FILE: &str = "launch.sh";
/// macOS external launcher script name opened by Terminal.app.
pub const LAUNCH_COMMAND_FILE: &str = "launch.command";

/// Kind of shell used to decide startup flags and quoting rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    /// PowerShell (`pwsh` or Windows PowerShell).
    PowerShell,
    /// GNU bash.
    Bash,
    /// zsh.
    Zsh,
    /// fish.
    Fish,
    /// Any other shell.
    Other,
}

impl ShellKind {
    /// Classifies `program` by its executable name.
    pub fn from_program(program: &Path) -> Self {
        let name = program
            .to_string_lossy()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let stem = name.strip_suffix(".exe").unwrap_or(&name);
        match stem {
            "pwsh" | "powershell" => Self::PowerShell,
            "bash" => Self::Bash,
            "zsh" => Self::Zsh,
            "fish" => Self::Fish,
            _ => Self::Other,
        }
    }

    /// Human readable label.
    pub fn label(self) -> &'static str {
        match self {
            Self::PowerShell => "PowerShell",
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::Other => "shell",
        }
    }
}

/// How a session is launched: an embedded PTY or a detached external terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellMode {
    /// Embedded PTY session owned by the application.
    Embedded,
    /// External terminal window; the shell scripts manage the lease.
    External,
}

/// Everything a [`crate::backend::TerminalBackend`] needs to launch a shell.
#[derive(Debug, Default)]
pub struct ShellSpec {
    /// Absolute path to the shell executable.
    pub program: PathBuf,
    /// Arguments passed to the shell.
    pub args: Vec<String>,
    /// Extra environment variables for the child process.
    pub env: Vec<(String, String)>,
    /// Optional working directory.
    pub cwd: Option<PathBuf>,
    /// Sanitized window title / banner.
    pub title: String,
    /// Session directory, when one was prepared.
    pub session_dir: Option<PathBuf>,
    /// Lease owned by embedded sessions and cleaned up on session shutdown/drop.
    pub lease: Option<SessionLease>,
}

/// A prepared shell session ready to be spawned or opened externally.
#[derive(Debug)]
pub struct PreparedShell {
    /// Spawn specification.
    pub spec: ShellSpec,
    /// Session directory holding the isolated kubeconfig and scripts.
    pub session_dir: PathBuf,
    /// External launcher script (`launch.sh` / `launch.command`) on Unix.
    pub launch_script: Option<PathBuf>,
    /// Non-fatal warnings to surface to the user.
    pub warnings: Vec<String>,
}

impl PreparedShell {
    /// Removes the session directory and releases its lease.
    pub fn cleanup(&mut self) {
        if let Some(lease) = self.spec.lease.as_mut() {
            let _ = lease.cleanup();
        }
        let _ = remove_session_dir(&self.session_dir);
    }
}

/// Resolves an executable from absolute `PATH` entries only.
pub(crate) fn find_in_path(name: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        // Never resolve relative to the current working directory.
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(name);
        // symlink_metadata sees Windows Store app execution aliases without following them.
        if fs::symlink_metadata(&candidate).is_ok() {
            return Some(candidate);
        }
    }
    None
}

/// Finds an executable on `PATH` (absolute entries only), never in the current directory.
pub fn find_executable(name: &str) -> Option<PathBuf> {
    find_in_path(name, std::env::var_os("PATH").as_deref())
}

/// Finds `kubectl` on `PATH` without falling back to the current directory.
pub fn find_kubectl() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        find_executable("kubectl.exe").or_else(|| find_executable("kubectl"))
    }
    #[cfg(not(windows))]
    {
        find_executable("kubectl")
    }
}

/// Discovers the user's preferred shell.
pub fn discover_shell() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(path) = find_executable("pwsh.exe") {
            return path;
        }
        let root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        return root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
    }

    #[cfg(unix)]
    {
        if let Some(shell) = std::env::var_os("SHELL") {
            let shell = PathBuf::from(shell);
            if shell.is_absolute() && fs::symlink_metadata(&shell).is_ok() {
                return shell;
            }
            if !shell.is_absolute()
                && let Some(name) = shell.file_name().and_then(|name| name.to_str())
                && let Some(found) = find_executable(name)
            {
                return found;
            }
        }
        for candidate in ["/bin/bash", "/bin/sh"] {
            let path = PathBuf::from(candidate);
            if fs::symlink_metadata(&path).is_ok() {
                return path;
            }
        }
        PathBuf::from("/bin/sh")
    }

    #[cfg(not(any(unix, windows)))]
    {
        PathBuf::from("sh")
    }
}

/// Quotes a literal for PowerShell single-quoted strings.
///
/// PowerShell treats the Unicode smart single quotes as single-quote delimiters too, so all five
/// delimiters are doubled to keep hostile names from terminating the string.
pub fn quote_powershell(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        match ch {
            '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => {
                quoted.push(ch);
                quoted.push(ch);
            }
            other => quoted.push(other),
        }
    }
    quoted.push('\'');
    quoted
}

/// Quotes a literal for POSIX shells (sh, bash, zsh).
pub fn quote_posix(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Quotes a literal for bash.
pub fn quote_bash(value: &str) -> String {
    quote_posix(value)
}

/// Quotes a literal for zsh.
pub fn quote_zsh(value: &str) -> String {
    quote_posix(value)
}

/// Quotes a literal for fish single-quoted strings.
pub fn quote_fish(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

/// Removes control characters from a display label.
pub fn sanitize_label(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// Builds the sanitized title/banner for a session.
pub fn format_title(connection_name: &str, context: &str, namespace: &str) -> String {
    let connection = sanitize_label(connection_name);
    let connection = if connection.is_empty() {
        "connection".to_string()
    } else {
        connection
    };
    format!(
        "Kestrel · {} › {} (ns: {})",
        connection,
        sanitize_label(context),
        sanitize_label(namespace)
    )
}

fn powershell_init(config_path: &str, lease_path: &str, title: &str, external: bool) -> String {
    let mut script = String::from("# Kestrel terminal session\r\n");
    if external {
        script.push_str(&format!(
            "$global:KestrelLease = [System.IO.File]::Open({}, \
             [System.IO.FileMode]::Create, [System.IO.FileAccess]::ReadWrite, \
             [System.IO.FileShare]::None)\r\n",
            quote_powershell(lease_path)
        ));
    }
    script.push_str(&format!(
        "$env:KUBECONFIG = {}\r\n",
        quote_powershell(config_path)
    ));
    script.push_str(&format!(
        "try {{ $Host.UI.RawUI.WindowTitle = {} }} catch {{ try {{ [Console]::Title = {} }} catch {{}} }}\r\n",
        quote_powershell(title),
        quote_powershell(title)
    ));
    script.push_str(&format!("Write-Host {}\r\n", quote_powershell(title)));
    script
}

fn bash_rcfile(config_path: &str, title: &str) -> String {
    format!(
        "# Kestrel terminal session\n\
         if [ -f \"$HOME/.bashrc\" ]; then\n\
             . \"$HOME/.bashrc\"\n\
         fi\n\
         export KUBECONFIG={}\n\
         printf '%s\\n' {}\n",
        quote_bash(config_path),
        quote_bash(title)
    )
}

fn zsh_rcfile(config_path: &str, title: &str) -> String {
    format!(
        "# Kestrel terminal session\n\
         if [ -f \"${{ZDOTDIR_ORIG:-$HOME}}/.zshrc\" ]; then\n\
             . \"${{ZDOTDIR_ORIG:-$HOME}}/.zshrc\"\n\
         fi\n\
         export KUBECONFIG={}\n\
         printf '%s\\n' {}\n",
        quote_zsh(config_path),
        quote_zsh(title)
    )
}

fn fish_command(config_path: &str, title: &str) -> String {
    format!(
        "set -gx KUBECONFIG {}; printf '%s\\n' {}",
        quote_fish(config_path),
        quote_fish(title)
    )
}

#[cfg_attr(windows, allow(dead_code))]
fn launch_script(program: &Path, args: &[String], env: &[(String, String)]) -> String {
    let mut script = String::from(
        "#!/bin/sh\n\
         set -u\n\
         umask 077\n\
         DIR=$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd)\n\
         printf '%s\\n' \"$$\" > \"$DIR/lease\"\n\
         cleanup() { rm -rf -- \"$DIR\"; }\n\
         trap cleanup EXIT HUP TERM\n",
    );

    for (key, value) in env {
        script.push_str(key);
        script.push('=');
        script.push_str(&quote_posix(value));
        script.push(' ');
    }
    script.push_str(&quote_posix(&program.to_string_lossy()));
    for arg in args {
        script.push(' ');
        script.push_str(&quote_posix(arg));
    }
    script.push('\n');
    script
}

/// Prepares an embedded shell session under the default session root.
pub fn prepare_embedded_shell(
    connection_name: &str,
    context: &ShellContext,
    shell_override: Option<&Path>,
) -> CoreResult<PreparedShell> {
    prepare_shell(
        connection_name,
        context,
        shell_override,
        ShellMode::Embedded,
    )
}

/// Prepares an external terminal session under the default session root.
pub fn prepare_external_shell(
    connection_name: &str,
    context: &ShellContext,
    shell_override: Option<&Path>,
) -> CoreResult<PreparedShell> {
    prepare_shell(
        connection_name,
        context,
        shell_override,
        ShellMode::External,
    )
}

/// Prepares a shell session under the default session root.
pub fn prepare_shell(
    connection_name: &str,
    context: &ShellContext,
    shell_override: Option<&Path>,
    mode: ShellMode,
) -> CoreResult<PreparedShell> {
    let root = crate::session_dir::default_shells_root()?;
    prepare_shell_in(&root, connection_name, context, shell_override, mode)
}

/// Prepares a shell session under an explicit `shells` root directory.
pub fn prepare_shell_in(
    root: &Path,
    connection_name: &str,
    context: &ShellContext,
    shell_override: Option<&Path>,
    mode: ShellMode,
) -> CoreResult<PreparedShell> {
    let session = SessionDir::create_in(root)?;
    let result =
        prepare_shell_for_session(&session, connection_name, context, shell_override, mode);
    if result.is_err() {
        let _ = session.cleanup();
    }
    result
}

fn prepare_shell_for_session(
    session: &SessionDir,
    connection_name: &str,
    context: &ShellContext,
    shell_override: Option<&Path>,
    mode: ShellMode,
) -> CoreResult<PreparedShell> {
    let program = match shell_override {
        Some(path) => path.to_path_buf(),
        None => discover_shell(),
    };
    let kind = ShellKind::from_program(&program);

    let config_path = session.write_file(CONFIG_FILE, context.kubeconfig.as_bytes(), false)?;
    let config_str = config_path.to_string_lossy().to_string();
    let title = format_title(connection_name, &context.context, &context.namespace);
    let mut warnings = context.warnings.clone();
    let mut args = Vec::new();
    // `KUBECONFIG` is only a file path, never a secret. Exporting it through the child
    // environment as well as the startup script fails closed (the session kubeconfig) even if a
    // user rc file execs another shell or PowerShell Constrained Language Mode blocks the script.
    let mut env = vec![("KUBECONFIG".to_string(), config_str.clone())];

    match kind {
        ShellKind::PowerShell => {
            let lease_path = session.path().join(LEASE_FILE);
            let init = powershell_init(
                &config_str,
                &lease_path.to_string_lossy(),
                &title,
                mode == ShellMode::External,
            );
            let init_path = session.write_file(INIT_PS1_FILE, init, false)?;
            let init_str = init_path.to_string_lossy();
            args = vec![
                "-NoLogo".to_string(),
                "-NoExit".to_string(),
                "-Command".to_string(),
                format!(
                    ". ([scriptblock]::Create((Get-Content -Raw -Encoding UTF8 -LiteralPath {})))",
                    quote_powershell(&init_str)
                ),
            ];
        }
        ShellKind::Bash => {
            let rcfile = bash_rcfile(&config_str, &title);
            let rcfile_path = session.write_file(BASHRC_FILE, rcfile, false)?;
            args = vec![
                "--rcfile".to_string(),
                rcfile_path.to_string_lossy().to_string(),
                "-i".to_string(),
            ];
        }
        ShellKind::Zsh => {
            let rcfile = zsh_rcfile(&config_str, &title);
            let _ = session.write_file(ZSHRC_FILE, rcfile, false)?;
            let session_dir = session.path().to_string_lossy().to_string();
            let original = std::env::var("ZDOTDIR")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .or_else(|| std::env::var("HOME").ok())
                .unwrap_or_default();
            env.push(("ZDOTDIR".to_string(), session_dir));
            env.push(("ZDOTDIR_ORIG".to_string(), original));
            args = vec!["-i".to_string()];
        }
        ShellKind::Fish => {
            let command = fish_command(&config_str, &title);
            args = vec!["-i".to_string(), "-C".to_string(), command];
        }
        ShellKind::Other => {
            warnings.push(format!(
                "shell '{}' is not specifically supported; KUBECONFIG is exported but no startup \
                 banner was installed",
                sanitize_label(&program.to_string_lossy())
            ));
        }
    }

    let launch_script = match mode {
        ShellMode::Embedded => None,
        ShellMode::External => prepare_external_script(session, &program, &args, &env)?,
    };

    let lease = match mode {
        ShellMode::Embedded => Some(session.create_lease()?),
        ShellMode::External => None,
    };

    let session_dir = session.path().to_path_buf();
    Ok(PreparedShell {
        spec: ShellSpec {
            program,
            args,
            env,
            cwd: None,
            title,
            session_dir: Some(session_dir.clone()),
            lease,
        },
        session_dir,
        launch_script,
        warnings,
    })
}

fn prepare_external_script(
    session: &SessionDir,
    _program: &Path,
    _args: &[String],
    _env: &[(String, String)],
) -> CoreResult<Option<PathBuf>> {
    #[cfg(unix)]
    {
        let script = launch_script(_program, _args, _env);
        let name = if cfg!(target_os = "macos") {
            LAUNCH_COMMAND_FILE
        } else {
            LAUNCH_SH_FILE
        };
        let path = session.write_file(name, script, true)?;
        Ok(Some(path))
    }
    #[cfg(not(unix))]
    {
        let _ = (session, _program, _args, _env);
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn sample_context() -> ShellContext {
        ShellContext {
            kubeconfig: "{\"apiVersion\":\"v1\"}".to_string(),
            context: "ctx-ü".to_string(),
            namespace: "ns-ğ".to_string(),
            warnings: vec!["provider warning".to_string()],
        }
    }

    fn unique_root() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("kestrel-shell-test-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn shell_kind_classifies_common_shells() {
        assert_eq!(
            ShellKind::from_program(Path::new("/usr/bin/pwsh")),
            ShellKind::PowerShell
        );
        assert_eq!(
            ShellKind::from_program(Path::new(r"C:\Program Files\PowerShell\7\pwsh.exe")),
            ShellKind::PowerShell
        );
        assert_eq!(
            ShellKind::from_program(Path::new("/bin/bash")),
            ShellKind::Bash
        );
        assert_eq!(
            ShellKind::from_program(Path::new("/bin/zsh")),
            ShellKind::Zsh
        );
        assert_eq!(
            ShellKind::from_program(Path::new("/usr/bin/fish")),
            ShellKind::Fish
        );
        assert_eq!(
            ShellKind::from_program(Path::new("/bin/dash")),
            ShellKind::Other
        );
    }

    #[test]
    fn quoting_handles_dangerous_characters_per_shell() {
        let nasty = "a'b\"c;d%e$f g İstanbul ğüşiöç \\";
        let ps = quote_powershell(nasty);
        assert!(ps.starts_with('\'') && ps.ends_with('\''));
        assert_eq!(ps.matches('\'').count(), 2 + 2, "every ' must be doubled");
        assert!(ps.contains("''"));

        let bash = quote_bash(nasty);
        assert!(bash.starts_with('\'') && bash.ends_with('\''));
        assert!(bash.contains("'\\''"));
        let zsh = quote_zsh(nasty);
        assert_eq!(zsh, bash);

        let fish = quote_fish(nasty);
        assert!(fish.starts_with('\'') && fish.ends_with('\''));
        assert!(fish.contains("\\'"));
        assert!(fish.contains("\\\\"));

        // POSIX quoting must round-trip through /bin/sh unchanged.
        #[cfg(unix)]
        {
            let output = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("printf '%s' {}", quote_posix(nasty)))
                .output()
                .expect("run sh");
            assert!(output.status.success());
            assert_eq!(String::from_utf8_lossy(&output.stdout), nasty);
        }
    }

    #[test]
    fn path_lookup_uses_absolute_path_entries_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("kubectl");
        fs::write(&exe, b"#!/bin/sh\n").unwrap();

        let path = std::env::join_paths([dir.path()]).unwrap();
        let found = find_in_path("kubectl", Some(path.as_os_str())).expect("found");
        assert_eq!(found, exe);

        // Relative PATH entries are ignored, so a file in the current directory is never used.
        let relative = OsStr::new(".");
        assert!(find_in_path("kubectl", Some(relative)).is_none());

        let missing = std::env::join_paths([dir.path()]).unwrap();
        assert!(find_in_path("definitely-not-here", Some(missing.as_os_str())).is_none());
    }

    #[test]
    fn title_strips_control_characters() {
        let title = format_title("my\nconn\x1b[31m", "ctx\r", "ns\tü");
        assert!(!title.chars().any(char::is_control), "{title:?}");
        assert!(title.contains("Kestrel"));
        assert!(title.contains("ctx"));
        assert!(title.contains("ns"));
        assert!(title.contains("ü"));
    }

    #[test]
    fn bash_rcfile_sources_user_bashrc_before_exporting_kubeconfig() {
        let root = unique_root();
        let mut prepared = prepare_shell_in(
            &root,
            "conn",
            &sample_context(),
            Some(Path::new("/bin/bash")),
            ShellMode::Embedded,
        )
        .expect("prepared");
        let rcfile = fs::read_to_string(prepared.session_dir.join(BASHRC_FILE)).unwrap();
        let source_pos = rcfile
            .find(". \"$HOME/.bashrc\"")
            .expect("sources ~/.bashrc");
        let export_pos = rcfile
            .find("export KUBECONFIG=")
            .expect("exports KUBECONFIG");
        assert!(
            source_pos < export_pos,
            "user bashrc must run before KUBECONFIG export:\n{rcfile}"
        );
        let args = &prepared.spec.args;
        assert_eq!(args[0], "--rcfile");
        assert_eq!(
            args[1],
            prepared.session_dir.join(BASHRC_FILE).to_string_lossy()
        );
        assert!(rcfile.contains("Kestrel · conn › ctx-ü (ns: ns-ğ)"));
        assert!(prepared.spec.lease.is_some());
        assert_eq!(prepared.warnings, vec!["provider warning".to_string()]);
        prepared.cleanup();
        assert!(
            !root
                .join(prepared.session_dir.file_name().unwrap())
                .exists()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zsh_fish_and_other_shells_get_expected_setup() {
        let root = unique_root();
        let context = sample_context();

        let mut zsh = prepare_shell_in(
            &root,
            "conn",
            &context,
            Some(Path::new("/usr/bin/zsh")),
            ShellMode::Embedded,
        )
        .expect("zsh");
        let zshrc = fs::read_to_string(zsh.session_dir.join(ZSHRC_FILE)).unwrap();
        let source_pos = zshrc
            .find(". \"${ZDOTDIR_ORIG:-$HOME}/.zshrc\"")
            .expect("sources original zshrc");
        let export_pos = zshrc.find("export KUBECONFIG=").expect("exports");
        assert!(source_pos < export_pos);
        assert!(
            zsh.spec
                .env
                .iter()
                .any(|(key, value)| key == "ZDOTDIR" && value == &zsh.session_dir.to_string_lossy())
        );
        zsh.cleanup();

        let mut fish = prepare_shell_in(
            &root,
            "conn",
            &context,
            Some(Path::new("/usr/bin/fish")),
            ShellMode::Embedded,
        )
        .expect("fish");
        assert_eq!(fish.spec.args[0], "-i");
        assert_eq!(fish.spec.args[1], "-C");
        assert!(fish.spec.args[2].contains("set -gx KUBECONFIG '"));
        fish.cleanup();

        let mut other = prepare_shell_in(
            &root,
            "conn",
            &context,
            Some(Path::new("/bin/dash")),
            ShellMode::Embedded,
        )
        .expect("other");
        assert!(other.spec.env.iter().any(|(key, _)| key == "KUBECONFIG"));
        assert!(
            other
                .warnings
                .iter()
                .any(|warning| warning.contains("dash"))
        );
        assert!(other.spec.args.is_empty());
        other.cleanup();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn every_shell_kind_exports_kubeconfig_in_the_child_environment() {
        let root = unique_root();
        let context = sample_context();
        for program in [
            Path::new("/usr/bin/pwsh"),
            Path::new("/bin/bash"),
            Path::new("/usr/bin/zsh"),
            Path::new("/usr/bin/fish"),
            Path::new("/bin/dash"),
        ] {
            let mut prepared =
                prepare_shell_in(&root, "conn", &context, Some(program), ShellMode::Embedded)
                    .expect("prepared");
            let kubeconfig = prepared
                .spec
                .env
                .iter()
                .find(|(key, _)| key == "KUBECONFIG")
                .map(|(_, value)| value.clone());
            assert!(
                kubeconfig.is_some(),
                "{program:?} must receive KUBECONFIG in its environment"
            );
            let config_path = kubeconfig.unwrap();
            assert_eq!(
                fs::read_to_string(&config_path).expect("session kubeconfig"),
                context.kubeconfig
            );
            prepared.cleanup();
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn powershell_quoting_doubles_ascii_and_unicode_single_quotes() {
        for quote in ['\'', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'] {
            let value = format!("x{quote}; Start-Process calc; #");
            let quoted = quote_powershell(&value);
            let expected = format!("'x{quote}{quote}; Start-Process calc; #'");
            assert_eq!(quoted, expected);
        }

        let injected = "x\u{2019}; Start-Process calc; #";
        let title = format_title("Bob\u{2019}s cluster", injected, "ns");
        let config_path = format!("/tmp/{injected}/config");
        let init = powershell_init(&config_path, "/tmp/lease", &title, false);
        assert!(
            init.contains(
                "$env:KUBECONFIG = '/tmp/x\u{2019}\u{2019}; Start-Process calc; #/config'"
            ),
            "path quoting must double smart quotes:\n{init}"
        );
        assert!(
            init.contains("'Kestrel · Bob\u{2019}\u{2019}s cluster › x\u{2019}\u{2019}; Start-Process calc; # (ns: ns)'"),
            "title quoting must double smart quotes:\n{init}"
        );
    }

    #[test]
    fn powershell_init_quotes_and_optionally_holds_lease() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("it's config");
        let lease = dir.path().join("lease");
        let title = "Kestrel · O'Brien › ctx (ns: ns)";
        let embedded = powershell_init(
            &config.to_string_lossy(),
            &lease.to_string_lossy(),
            title,
            false,
        );
        assert!(embedded.contains("$env:KUBECONFIG = '"));
        assert!(embedded.contains("''"));
        assert!(!embedded.contains("KestrelLease"));
        assert!(embedded.contains("WindowTitle"));

        let external = powershell_init(
            &config.to_string_lossy(),
            &lease.to_string_lossy(),
            title,
            true,
        );
        assert!(external.contains("FileShare]::None"));
        assert!(external.contains("$global:KestrelLease"));
    }

    #[cfg(unix)]
    #[test]
    fn external_unix_prepares_executable_launch_script() {
        use std::os::unix::fs::PermissionsExt;

        let root = unique_root();
        let mut prepared = prepare_shell_in(
            &root,
            "conn",
            &sample_context(),
            Some(Path::new("/bin/bash")),
            ShellMode::External,
        )
        .expect("prepared");
        let script_path = prepared.launch_script.clone().expect("launch script");
        let script = fs::read_to_string(&script_path).unwrap();
        assert!(script.contains("trap cleanup EXIT HUP TERM"));
        assert!(script.contains("lease"));
        assert!(script.contains("--rcfile"));
        assert!(!script.contains("exec "));
        assert!(prepared.spec.lease.is_none());
        let mode = fs::metadata(&script_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(script_path.exists());
        prepared.cleanup();
        let _ = fs::remove_dir_all(&root);
    }
}
