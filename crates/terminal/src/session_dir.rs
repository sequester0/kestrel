//! Private per-session directories and lease tracking for terminal shells.
//!
//! Each shell session gets an isolated directory under `<base>/shells/<uuid>` containing the
//! kubeconfig, shell startup scripts and a `lease` marker. On Unix the directory is created with
//! mode `0700` and files with `0600` (or `0700` for executable launchers); on Windows the lease
//! file is held open with no sharing. The sweep job only removes directories older than five
//! minutes whose lease is free.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use directories::ProjectDirs;
use kestrel_core::{CoreError, CoreResult};
use uuid::Uuid;

/// Name of the isolated kubeconfig file inside a session directory.
pub const CONFIG_FILE: &str = "config";
/// Name of the lease marker file inside a session directory.
pub const LEASE_FILE: &str = "lease";
/// Session directories younger than this are never swept.
pub const STALE_AFTER: Duration = Duration::from_secs(5 * 60);

/// Returns the default parent directory for shell sessions.
///
/// On Linux the runtime directory (typically tmpfs) is preferred so terminal sessions do not
/// wear the SD card; other platforms use the local data directory.
pub fn default_shells_root() -> CoreResult<PathBuf> {
    let dirs =
        ProjectDirs::from("dev", "kestrel", "kestrel").ok_or(CoreError::ConfigDirUnavailable)?;
    #[cfg(target_os = "linux")]
    let base = dirs
        .runtime_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| dirs.data_local_dir().to_path_buf());
    #[cfg(not(target_os = "linux"))]
    let base = dirs.data_local_dir().to_path_buf();
    Ok(base.join("shells"))
}

/// A unique, private directory for one terminal session.
#[derive(Debug)]
pub struct SessionDir {
    path: PathBuf,
}

impl SessionDir {
    /// Creates a session directory under the platform default root.
    pub fn create() -> CoreResult<Self> {
        let root = default_shells_root()?;
        Self::create_in(&root)
    }

    /// Creates a session directory under an explicit root directory.
    pub fn create_in(root: &Path) -> CoreResult<Self> {
        ensure_private_dir(root)?;
        let path = root.join(Uuid::new_v4().to_string());
        ensure_private_dir(&path)?;
        Ok(Self { path })
    }

    /// Filesystem path of this session directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes one file inside the directory, refusing to overwrite existing files.
    ///
    /// On Unix non-executable files are created with mode `0600` and executable files with mode
    /// `0700`.
    pub fn write_file(
        &self,
        name: &str,
        contents: impl AsRef<[u8]>,
        executable: bool,
    ) -> CoreResult<PathBuf> {
        write_private_file(&self.path, name, contents.as_ref(), executable)
    }

    /// Creates the exclusive lease for an embedded session.
    pub fn create_lease(&self) -> CoreResult<SessionLease> {
        SessionLease::create(&self.path)
    }

    /// Removes the session directory and all of its files.
    pub fn cleanup(&self) -> CoreResult<()> {
        remove_session_dir(&self.path)
    }
}

/// Exclusive lease held by an embedded session until it is cleaned up or dropped.
#[derive(Debug)]
pub struct SessionLease {
    dir: PathBuf,
    file: Option<File>,
    cleaned: bool,
}

impl SessionLease {
    fn create(dir: &Path) -> CoreResult<Self> {
        let lease_path = dir.join(LEASE_FILE);

        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&lease_path)?;
            fs::set_permissions(&lease_path, fs::Permissions::from_mode(0o600))?;
            writeln!(file, "{}", std::process::id())?;
            file.flush()?;
            file
        };

        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;

            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .share_mode(0)
                .open(&lease_path)?
        };

        #[cfg(not(any(unix, windows)))]
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lease_path)?;

        Ok(Self {
            dir: dir.to_path_buf(),
            file: Some(file),
            cleaned: false,
        })
    }

    /// Directory protected by this lease.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Removes the lease's session directory. Idempotent.
    pub fn cleanup(&mut self) -> CoreResult<()> {
        if self.cleaned {
            return Ok(());
        }
        self.cleaned = true;
        // Close the lease handle first so Windows allows directory removal.
        drop(self.file.take());
        remove_session_dir(&self.dir)
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

/// Removes a session directory, retrying briefly on Windows sharing violations.
pub fn remove_session_dir(path: &Path) -> CoreResult<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => remove_retry(path, err),
    }
}

#[cfg(not(windows))]
fn remove_retry(path: &Path, err: io::Error) -> CoreResult<()> {
    let _ = path;
    Err(CoreError::Io(err))
}

#[cfg(windows)]
fn remove_retry(path: &Path, err: io::Error) -> CoreResult<()> {
    let mut last = err;
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(50));
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => last = err,
        }
    }
    Err(CoreError::Io(last))
}

fn ensure_private_dir(path: &Path) -> CoreResult<()> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(CoreError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a directory", path.display()),
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

                let mut builder = DirBuilder::new();
                builder.recursive(true).mode(0o700);
                match builder.create(path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(CoreError::Io(err)),
                }
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            #[cfg(not(unix))]
            {
                let mut builder = DirBuilder::new();
                builder.recursive(true);
                match builder.create(path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(CoreError::Io(err)),
                }
            }
        }
        Err(err) => return Err(CoreError::Io(err)),
    }
    Ok(())
}

fn write_private_file(
    dir: &Path,
    name: &str,
    contents: &[u8],
    executable: bool,
) -> CoreResult<PathBuf> {
    let path = dir.join(name);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mode = if executable { 0o700 } else { 0o600 };
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        file.write_all(contents)?;
        file.flush()?;
    }

    #[cfg(not(unix))]
    {
        let _ = executable;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        file.write_all(contents)?;
        file.flush()?;
    }

    Ok(path)
}

/// Deletes stale session directories under the default root.
pub fn sweep_stale_sessions() -> CoreResult<usize> {
    let root = default_shells_root()?;
    sweep_stale_sessions_in(&root, STALE_AFTER)
}

/// Deletes session directories under `root` that are older than `min_age` and whose lease is free.
pub fn sweep_stale_sessions_in(root: &Path, min_age: Duration) -> CoreResult<usize> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(CoreError::Io(err)),
    };

    let now = SystemTime::now();
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if !metadata.is_dir() {
            continue;
        }
        let modified = metadata.modified().or_else(|_| metadata.created()).ok();
        let Some(modified) = modified else {
            continue;
        };
        let old_enough = now
            .duration_since(modified)
            .map(|age| age >= min_age)
            .unwrap_or(false);
        if !old_enough {
            continue;
        }
        if !lease_is_free(&path) {
            continue;
        }
        if remove_session_dir(&path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

fn lease_is_free(dir: &Path) -> bool {
    let lease_path = dir.join(LEASE_FILE);

    #[cfg(unix)]
    {
        use rustix::io::Errno;
        use rustix::process::{Pid, test_kill_process};

        let contents = match fs::read_to_string(&lease_path) {
            Ok(contents) => contents,
            Err(_) => return true,
        };
        let pid = match contents.trim().parse::<i32>() {
            Ok(pid) if pid > 0 => pid,
            _ => return true,
        };
        let Some(pid) = Pid::from_raw(pid) else {
            return true;
        };
        match test_kill_process(pid) {
            Ok(()) => false,
            Err(err) => err.raw_os_error() == Errno::SRCH.raw_os_error(),
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        match OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&lease_path)
        {
            Ok(_) => true,
            Err(err) if err.kind() == io::ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        match OpenOptions::new().read(true).write(true).open(&lease_path) {
            Ok(_) => true,
            Err(err) if err.kind() == io::ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backdate(path: &Path, age: Duration) {
        let modified = SystemTime::now() - age;
        let times = fs::FileTimes::new().set_modified(modified);
        let mut options = OpenOptions::new();
        // Windows opens a directory only with backup semantics, and changing its times needs
        // write access.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            options.write(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        }
        #[cfg(not(windows))]
        options.read(true);
        let file = options.open(path).expect("open for timestamps");
        file.set_times(times).expect("set mtime");
    }

    #[test]
    // The script paths are only inspected by the Unix permission checks.
    #[cfg_attr(not(unix), allow(unused_variables))]
    fn creates_private_directories_and_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session = SessionDir::create_in(temp.path()).expect("session");
        let config = session
            .write_file(CONFIG_FILE, b"kubeconfig", false)
            .unwrap();
        let script = session
            .write_file("launch.sh", b"#!/bin/sh\n", true)
            .unwrap();
        let command = session
            .write_file("launch.command", b"#!/bin/sh\n", true)
            .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let dir_mode = fs::metadata(session.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            let config_mode = fs::metadata(&config).unwrap().permissions().mode() & 0o777;
            assert_eq!(config_mode, 0o600);
            let script_mode = fs::metadata(&script).unwrap().permissions().mode() & 0o777;
            assert_eq!(script_mode, 0o700);
            let command_mode = fs::metadata(&command).unwrap().permissions().mode() & 0o777;
            assert_eq!(command_mode, 0o700);
        }

        // create_new refuses to overwrite an existing file.
        assert!(session.write_file(CONFIG_FILE, b"other", false).is_err());
    }

    #[test]
    fn lease_cleans_up_directory_on_drop_and_explicit_cleanup() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session = SessionDir::create_in(temp.path()).expect("session");
        let dir = session.path().to_path_buf();
        session.write_file(CONFIG_FILE, b"secret", false).unwrap();
        let lease = session.create_lease().expect("lease");
        assert_eq!(lease.dir(), dir);

        let mut lease = lease;
        lease.cleanup().expect("cleanup");
        assert!(!dir.exists());

        let session = SessionDir::create_in(temp.path()).expect("session");
        let dir = session.path().to_path_buf();
        let lease = session.create_lease().expect("lease");
        drop(lease);
        assert!(!dir.exists());
    }

    #[test]
    fn sweeper_removes_old_dead_leases_only() {
        let temp = tempfile::tempdir().expect("tempdir");

        // Old directory with a dead PID: removed.
        let dead = SessionDir::create_in(temp.path()).expect("session");
        fs::write(dead.path().join(LEASE_FILE), format!("{}\n", i32::MAX)).unwrap();
        backdate(dead.path(), Duration::from_secs(600));

        // Old directory with an invalid lease: removed.
        let invalid = SessionDir::create_in(temp.path()).expect("session");
        fs::write(invalid.path().join(LEASE_FILE), "not-a-pid").unwrap();
        backdate(invalid.path(), Duration::from_secs(600));

        // Old directory without any lease yet: removed.
        let missing = SessionDir::create_in(temp.path()).expect("session");
        backdate(missing.path(), Duration::from_secs(600));

        // Old directory with a live lease: kept.
        let live = SessionDir::create_in(temp.path()).expect("session");
        let mut live_lease = live.create_lease().expect("lease");
        backdate(live.path(), Duration::from_secs(600));

        // Fresh directory with a dead lease: kept.
        let fresh = SessionDir::create_in(temp.path()).expect("session");
        fs::write(fresh.path().join(LEASE_FILE), format!("{}\n", i32::MAX)).unwrap();

        let removed = sweep_stale_sessions_in(temp.path(), STALE_AFTER).expect("sweep");
        assert_eq!(removed, 3);
        assert!(!dead.path().exists());
        assert!(!invalid.path().exists());
        assert!(!missing.path().exists());
        assert!(live.path().exists());
        assert!(fresh.path().exists());

        live_lease.cleanup().expect("cleanup live");
        assert!(!live.path().exists());
    }
}
