//! Update service implementation and platform-specific installers.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use async_trait::async_trait;
use kestrel_core::{
    AppliedUpdate, AvailableUpdate, CoreError, CoreResult, DownloadProgress, InstallMode,
    StagedUpdate, UpdateService,
};
use kestrel_provider_http::reqwest;
use semver::Version;
use tokio::sync::watch;

use crate::download;
use crate::source::{self, Endpoints};
use crate::{STAGING_PREFIX, STALE_STAGING_AGE, unique_staging_path};

/// GitHub-backed Kestrel updater.
pub struct GithubUpdater {
    current_version: Version,
    current_exe: PathBuf,
    cache_dir: PathBuf,
    client: reqwest::Client,
    endpoints: Endpoints,
}

impl GithubUpdater {
    /// Creates an updater for the running Kestrel build.
    ///
    /// `current_exe` is captured at startup so later platform probes that read `/proc/self/exe`
    /// cannot fail after the old Linux executable has been replaced or removed.
    pub fn new(
        current_version: impl AsRef<str>,
        current_exe: impl Into<PathBuf>,
        cache_dir: impl Into<PathBuf>,
    ) -> CoreResult<Self> {
        Self::from_parts(
            current_version.as_ref(),
            current_exe.into(),
            cache_dir.into(),
            Endpoints::production(),
        )
    }

    fn from_parts(
        current_version: &str,
        current_exe: PathBuf,
        cache_dir: PathBuf,
        endpoints: Endpoints,
    ) -> CoreResult<Self> {
        let trimmed_version = current_version.trim();
        let current_version = Version::parse(trimmed_version).map_err(|err| {
            CoreError::InvalidConfig(format!(
                "invalid current Kestrel version `{trimmed_version}`: {err}"
            ))
        })?;
        let client = download::build_client(&current_version)?;
        Ok(Self {
            current_version,
            current_exe,
            cache_dir,
            client,
            endpoints,
        })
    }

    /// Checks whether a newer official release is available.
    pub async fn check(&self) -> CoreResult<Option<AvailableUpdate>> {
        download::check(
            &self.client,
            &self.endpoints,
            &self.current_version,
            &self.current_exe,
            &self.cache_dir,
        )
        .await
    }

    /// Downloads and verifies `update`, reporting progress through `progress`.
    pub async fn download(
        &self,
        update: &AvailableUpdate,
        progress: watch::Sender<DownloadProgress>,
    ) -> CoreResult<StagedUpdate> {
        if update.install == InstallMode::BrowserOnly {
            return Err(CoreError::Unsupported(
                "browser-only updates must be downloaded from the release page",
            ));
        }
        let version = Version::parse(&update.version).map_err(|err| {
            CoreError::Provider(format!(
                "invalid update version `{}`: {err}",
                update.version
            ))
        })?;
        if !version.pre.is_empty() || !version.build.is_empty() {
            return Err(CoreError::Provider(format!(
                "update version `{}` is not a stable release",
                update.version
            )));
        }
        let target = source::current_target().ok_or(CoreError::Unsupported(
            "automatic updates are not supported on this platform",
        ))?;
        if update.install != target.install_mode {
            return Err(CoreError::Provider(format!(
                "update install mode {:?} does not match the platform mode {:?}",
                update.install, target.install_mode
            )));
        }
        download::download(
            &self.client,
            &self.endpoints,
            download::DownloadSpec {
                current_exe: &self.current_exe,
                cache_dir: &self.cache_dir,
                version: &version,
                asset_name: target.asset_name,
                install_mode: target.install_mode,
                progress,
            },
        )
        .await
    }

    /// Applies a staged update.
    pub fn apply(&self, staged: &StagedUpdate) -> CoreResult<AppliedUpdate> {
        let metadata = std::fs::symlink_metadata(&staged.path)?;
        if !metadata.file_type().is_file() {
            return Err(CoreError::Provider(format!(
                "staged update is not a regular file: {}",
                staged.path.display()
            )));
        }
        match staged.install {
            InstallMode::BrowserOnly => Err(CoreError::Unsupported(
                "browser-only updates cannot be applied automatically",
            )),
            InstallMode::OpenInstaller => self.apply_installer(staged),
            InstallMode::RestartInPlace => self.apply_restart_in_place(staged),
        }
    }

    #[cfg(target_os = "macos")]
    fn apply_installer(&self, staged: &StagedUpdate) -> CoreResult<AppliedUpdate> {
        let status = std::process::Command::new("/usr/bin/open")
            .arg(&staged.path)
            .status()
            .map_err(CoreError::Io)?;
        if !status.success() {
            return Err(CoreError::Io(std::io::Error::other(format!(
                "could not open installer {}: /usr/bin/open exited with {status}",
                staged.path.display()
            ))));
        }
        Ok(AppliedUpdate::QuitForInstaller)
    }

    #[cfg(not(target_os = "macos"))]
    fn apply_installer(&self, _staged: &StagedUpdate) -> CoreResult<AppliedUpdate> {
        Err(CoreError::Unsupported(
            "installer mode is only supported on macOS",
        ))
    }

    #[cfg(windows)]
    fn apply_restart_in_place(&self, staged: &StagedUpdate) -> CoreResult<AppliedUpdate> {
        swap_windows_executable(&self.current_exe, &staged.path)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn apply_restart_in_place(&self, staged: &StagedUpdate) -> CoreResult<AppliedUpdate> {
        let target = source::current_target().ok_or(CoreError::Unsupported(
            "in-place updates are not supported on this platform",
        ))?;
        let expected_entry = target.archive_entry.ok_or(CoreError::Unsupported(
            "this platform has no Linux archive entry",
        ))?;
        let parent = install_dir(&self.current_exe)?;
        let extracted =
            crate::archive::extract_linux_binary(&staged.path, expected_entry, &parent)?;
        if let Err(err) = std::fs::rename(&extracted, &self.current_exe) {
            let _ = std::fs::remove_file(&extracted);
            return Err(CoreError::Io(err));
        }
        if let Err(err) = std::fs::remove_file(&staged.path) {
            tracing::debug!(
                error = %err,
                path = %staged.path.display(),
                "could not remove staged update archive after applying"
            );
        }
        Ok(AppliedUpdate::Restart {
            executable: self.current_exe.clone(),
        })
    }

    #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
    fn apply_restart_in_place(&self, _staged: &StagedUpdate) -> CoreResult<AppliedUpdate> {
        Err(CoreError::Unsupported(
            "in-place updates are not supported on this platform",
        ))
    }

    #[cfg(test)]
    pub(crate) fn with_endpoints(
        current_version: &str,
        current_exe: impl Into<PathBuf>,
        cache_dir: impl Into<PathBuf>,
        endpoints: Endpoints,
    ) -> CoreResult<Self> {
        Self::from_parts(
            current_version,
            current_exe.into(),
            cache_dir.into(),
            endpoints,
        )
    }

    #[cfg(test)]
    pub(crate) fn client(&self) -> &reqwest::Client {
        &self.client
    }

    #[cfg(test)]
    pub(crate) fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }
}

#[async_trait]
impl UpdateService for GithubUpdater {
    async fn check(&self) -> CoreResult<Option<AvailableUpdate>> {
        GithubUpdater::check(self).await
    }

    async fn download(
        &self,
        update: &AvailableUpdate,
        progress: watch::Sender<DownloadProgress>,
    ) -> CoreResult<StagedUpdate> {
        GithubUpdater::download(self, update, progress).await
    }

    fn apply(&self, staged: &StagedUpdate) -> CoreResult<AppliedUpdate> {
        GithubUpdater::apply(self, staged)
    }
}

/// Returns the directory containing `current_exe`.
pub(crate) fn install_dir(current_exe: &Path) -> CoreResult<PathBuf> {
    let parent = current_exe
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(parent.to_path_buf())
}

/// Probes whether the install directory for `current_exe` accepts new files.
pub(crate) fn install_dir_writable_for(current_exe: &Path) -> bool {
    match install_dir(current_exe) {
        Ok(dir) => probe_directory_writable(&dir),
        Err(_) => false,
    }
}

/// Ensures the cache directory exists and accepts new files.
pub(crate) fn cache_dir_writable_for(cache_dir: &Path) -> bool {
    std::fs::create_dir_all(cache_dir).is_ok() && probe_directory_writable(cache_dir)
}

pub(crate) fn probe_directory_writable(dir: &Path) -> bool {
    let probe_path = unique_staging_path(dir, "-probe");
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_path)
    {
        Ok(mut file) => {
            let write_ok = file.write_all(b"ok").is_ok();
            drop(file);
            let _ = std::fs::remove_file(&probe_path);
            write_ok
        }
        Err(_) => false,
    }
}

/// Replaces the executable on Windows by renaming the running binary aside and moving the
/// staged executable into place.
///
/// Compiled under `cfg(test)` as well so the swap and rollback logic is exercised on Linux CI.
#[cfg(any(windows, test))]
const SWAP_RETRIES: usize = 5;

#[cfg(any(windows, test))]
const SWAP_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(100);

#[cfg(any(windows, test))]
fn swap_windows_executable(current_exe: &Path, staged_exe: &Path) -> CoreResult<AppliedUpdate> {
    let parent = install_dir(current_exe)?;
    let file_name = current_exe
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            CoreError::Internal(format!(
                "executable path has no file name: {}",
                current_exe.display()
            ))
        })?;
    let backup = parent.join(format!("{file_name}.{}.old", std::process::id()));

    match std::fs::symlink_metadata(&backup) {
        Ok(metadata) if metadata.file_type().is_file() => {
            let _ = std::fs::remove_file(&backup);
        }
        Ok(_) => {
            return Err(CoreError::Internal(format!(
                "backup path is not a regular file: {}",
                backup.display()
            )));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(CoreError::Io(err)),
    }

    std::fs::rename(current_exe, &backup)?;

    let mut last_error = None;
    let mut replaced = false;
    for attempt in 0..=SWAP_RETRIES {
        match std::fs::rename(staged_exe, current_exe) {
            Ok(()) => {
                replaced = true;
                break;
            }
            Err(err) => {
                last_error = Some(err);
                if attempt < SWAP_RETRIES {
                    std::thread::sleep(SWAP_RETRY_DELAY);
                }
            }
        }
    }

    if !replaced {
        let replace_error = last_error
            .map(|err| err.to_string())
            .unwrap_or_else(|| "unknown error".to_string());
        return match std::fs::rename(&backup, current_exe) {
            Ok(()) => Err(CoreError::Provider(format!(
                "could not replace {}: {replace_error}; restored the previous executable",
                current_exe.display()
            ))),
            Err(rollback_error) => Err(CoreError::Internal(format!(
                "could not replace {}: {replace_error}; rollback failed: {rollback_error}",
                current_exe.display()
            ))),
        };
    }

    Ok(AppliedUpdate::Restart {
        executable: current_exe.to_path_buf(),
    })
}

/// Removes stale updater files left behind by earlier runs.
///
/// Only regular files are touched: symlinks are never followed and directories are never
/// removed. Staging files newer than 24 hours are preserved so another running instance's active
/// download is not disturbed.
pub fn cleanup_stale_files(current_exe: &Path, cache_dir: Option<&Path>) {
    let exe_dir = current_exe
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    cleanup_old_executables(exe_dir, current_exe);
    cleanup_staging_files(exe_dir, false);
    if let Some(cache_dir) = cache_dir {
        cleanup_staging_files(cache_dir, true);
    }
}

fn cleanup_old_executables(dir: &Path, current_exe: &Path) {
    let Some(exe_name) = current_exe.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let prefix = format!("{exe_name}.");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(remainder) = name.strip_prefix(prefix.as_str()) else {
            continue;
        };
        let Some(digits) = remainder.strip_suffix(".old") else {
            continue;
        };
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_file() {
            continue;
        }
        let _ = std::fs::remove_file(&path);
    }
}

fn cleanup_staging_files(dir: &Path, include_dmgs: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let is_staging = name.starts_with(STAGING_PREFIX);
        let is_dmg = include_dmgs
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("dmg"));
        if !is_staging && !is_dmg {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age >= STALE_STAGING_AGE {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::STAGING_PREFIX;
    #[cfg(target_os = "linux")]
    use flate2::Compression;
    #[cfg(target_os = "linux")]
    use flate2::write::GzEncoder;
    #[cfg(target_os = "linux")]
    use std::io::Cursor;
    #[cfg(target_os = "linux")]
    use tar::{Builder, Header};
    use tempfile::TempDir;

    #[cfg(target_os = "linux")]
    fn staging_entries(dir: &Path) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(STAGING_PREFIX))
            })
            .collect()
    }

    fn set_age(path: &Path, age: std::time::Duration) {
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn build_linux_archive(entry: &str, data: &[u8]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = Builder::new(encoder);
        let mut header = Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        builder
            .append_data(&mut header, entry, Cursor::new(data))
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn new_rejects_invalid_current_version() {
        let temp = TempDir::new().unwrap();
        let err = GithubUpdater::new(
            "not-a-version",
            temp.path().join("kestrel"),
            temp.path().join("cache"),
        )
        .err()
        .expect("invalid version should fail");
        assert!(matches!(err, CoreError::InvalidConfig(_)));
    }

    #[test]
    fn swap_replaces_contents_and_preserves_filename() {
        let temp = TempDir::new().unwrap();
        let exe = temp.path().join("custom-kestrel");
        std::fs::write(&exe, b"old-binary").unwrap();
        let staged = unique_staging_path(temp.path(), "-new.exe");
        std::fs::write(&staged, b"new-binary").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let applied = swap_windows_executable(&exe, &staged).unwrap();
        assert_eq!(
            applied,
            AppliedUpdate::Restart {
                executable: exe.clone()
            }
        );
        assert_eq!(exe.file_name().unwrap(), "custom-kestrel");
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary");
        assert!(!staged.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
        let backup = temp
            .path()
            .join(format!("custom-kestrel.{}.old", std::process::id()));
        assert_eq!(std::fs::read(&backup).unwrap(), b"old-binary");
    }

    #[test]
    fn swap_rolls_back_when_replacement_fails() {
        let temp = TempDir::new().unwrap();
        let exe = temp.path().join("kestrel");
        std::fs::write(&exe, b"original-binary").unwrap();
        let missing_staged = temp.path().join("missing-new-binary");

        let err = swap_windows_executable(&exe, &missing_staged).unwrap_err();
        assert!(err.to_string().contains("restored"));
        assert_eq!(std::fs::read(&exe).unwrap(), b"original-binary");
        let backup = temp
            .path()
            .join(format!("kestrel.{}.old", std::process::id()));
        assert!(!backup.exists(), "backup must be rolled back into place");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_apply_extracts_replaces_and_sets_0755() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let exe = temp.path().join("kestrel");
        std::fs::write(&exe, b"old-binary").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o644)).unwrap();
        let cache = temp.path().join("cache");
        let target = source::current_target().unwrap();
        let entry = target.archive_entry.unwrap();
        let archive_bytes = build_linux_archive(entry, b"new-linux-binary");
        let staged_path = unique_staging_path(temp.path(), "-staged.tar.gz");
        std::fs::write(&staged_path, archive_bytes).unwrap();

        let updater = GithubUpdater::new("0.1.0", &exe, &cache).unwrap();
        let staged = StagedUpdate {
            version: "0.2.0".to_string(),
            path: staged_path.clone(),
            install: InstallMode::RestartInPlace,
        };
        let applied = updater.apply(&staged).unwrap();
        assert_eq!(
            applied,
            AppliedUpdate::Restart {
                executable: exe.clone()
            }
        );
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-linux-binary");
        let mode = std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        assert_eq!(exe.file_name().unwrap(), "kestrel");
        assert!(!staged_path.exists(), "staged archive should be removed");
        assert!(staging_entries(temp.path()).is_empty());
    }

    #[test]
    fn apply_rejects_browser_only_and_non_regular_staged_paths() {
        let temp = TempDir::new().unwrap();
        let exe = temp.path().join("kestrel");
        std::fs::write(&exe, b"old").unwrap();
        let staged_path = temp.path().join("staged");
        std::fs::write(&staged_path, b"bytes").unwrap();
        let updater = GithubUpdater::new("0.1.0", &exe, temp.path().join("cache")).unwrap();

        let browser_only = StagedUpdate {
            version: "0.2.0".to_string(),
            path: staged_path.clone(),
            install: InstallMode::BrowserOnly,
        };
        assert!(updater.apply(&browser_only).is_err());

        let missing = StagedUpdate {
            version: "0.2.0".to_string(),
            path: temp.path().join("does-not-exist"),
            install: InstallMode::RestartInPlace,
        };
        assert!(updater.apply(&missing).is_err());

        #[cfg(unix)]
        {
            let link = temp.path().join("staged-link");
            std::os::unix::fs::symlink(&staged_path, &link).unwrap();
            let symlinked = StagedUpdate {
                version: "0.2.0".to_string(),
                path: link,
                install: InstallMode::RestartInPlace,
            };
            assert!(updater.apply(&symlinked).is_err());
        }
    }

    #[test]
    fn cleanup_removes_stale_files_and_preserves_recent_and_unrelated() {
        let temp = TempDir::new().unwrap();
        let exe_dir = temp.path().join("bin");
        let cache_dir = temp.path().join("cache");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        let exe = exe_dir.join("kestrel.exe");
        std::fs::write(&exe, b"current").unwrap();

        let old_pid_file = exe_dir.join("kestrel.exe.12345.old");
        std::fs::write(&old_pid_file, b"old").unwrap();
        let other_old = exe_dir.join("kestrel.exe.99.old");
        std::fs::write(&other_old, b"old").unwrap();

        let unrelated_old = exe_dir.join("kestrel.exe.backup");
        std::fs::write(&unrelated_old, b"keep").unwrap();
        let non_digit_old = exe_dir.join("kestrel.exe.abc.old");
        std::fs::write(&non_digit_old, b"keep").unwrap();
        let foreign_old = exe_dir.join("other.123.old");
        std::fs::write(&foreign_old, b"keep").unwrap();

        let stale_exe_staging = exe_dir.join(".kestrel-update-old-linux.tar.gz");
        std::fs::write(&stale_exe_staging, b"stale").unwrap();
        set_age(
            &stale_exe_staging,
            std::time::Duration::from_secs(25 * 60 * 60),
        );
        let recent_exe_staging = exe_dir.join(".kestrel-update-recent-linux.tar.gz");
        std::fs::write(&recent_exe_staging, b"active").unwrap();

        let stale_cache_staging = cache_dir.join(".kestrel-update-old-macos.dmg");
        std::fs::write(&stale_cache_staging, b"stale").unwrap();
        set_age(
            &stale_cache_staging,
            std::time::Duration::from_secs(25 * 60 * 60),
        );
        let recent_cache_staging = cache_dir.join(".kestrel-update-recent-macos.dmg");
        std::fs::write(&recent_cache_staging, b"active").unwrap();
        let stale_cached_dmg = cache_dir.join("Kestrel-0.1.0.dmg");
        std::fs::write(&stale_cached_dmg, b"stale").unwrap();
        set_age(
            &stale_cached_dmg,
            std::time::Duration::from_secs(25 * 60 * 60),
        );
        let recent_cached_dmg = cache_dir.join("Kestrel-0.2.0.dmg");
        std::fs::write(&recent_cached_dmg, b"fresh").unwrap();
        let unrelated_cache_file = cache_dir.join("notes.txt");
        std::fs::write(&unrelated_cache_file, b"keep").unwrap();
        set_age(
            &unrelated_cache_file,
            std::time::Duration::from_secs(25 * 60 * 60),
        );
        let cache_dir_named_dmg = cache_dir.join("Kestrel-directory.dmg");
        std::fs::create_dir(&cache_dir_named_dmg).unwrap();

        cleanup_stale_files(&exe, Some(&cache_dir));

        assert!(!old_pid_file.exists());
        assert!(!other_old.exists());
        assert!(unrelated_old.exists());
        assert!(non_digit_old.exists());
        assert!(foreign_old.exists());
        assert!(exe.exists());
        assert!(!stale_exe_staging.exists());
        assert!(recent_exe_staging.exists());
        assert!(!stale_cache_staging.exists());
        assert!(recent_cache_staging.exists());
        assert!(!stale_cached_dmg.exists());
        assert!(recent_cached_dmg.exists());
        assert!(unrelated_cache_file.exists());
        assert!(cache_dir_named_dmg.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_does_not_follow_or_remove_symlinks() {
        let temp = TempDir::new().unwrap();
        let exe = temp.path().join("kestrel");
        std::fs::write(&exe, b"current").unwrap();
        let target = temp.path().join("target.txt");
        std::fs::write(&target, b"do-not-delete").unwrap();
        let symlink_old = temp
            .path()
            .join(format!("kestrel.{}.old", std::process::id()));
        std::os::unix::fs::symlink(&target, &symlink_old).unwrap();
        let symlink_staging = temp.path().join(".kestrel-update-symlink");
        std::os::unix::fs::symlink(&target, &symlink_staging).unwrap();
        set_age(&target, std::time::Duration::from_secs(25 * 60 * 60));

        cleanup_stale_files(&exe, None);

        assert!(target.exists());
        assert!(std::fs::symlink_metadata(&symlink_old).is_ok());
        assert!(std::fs::symlink_metadata(&symlink_staging).is_ok());
    }
}
