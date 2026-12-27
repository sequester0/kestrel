//! Self-updater engine for Kestrel.
//!
//! Checks the official GitHub releases feed, downloads release assets over strict HTTPS redirects,
//! verifies SHA-256 checksums from `SHA256SUMS.txt`, and applies updates safely on Windows,
//! macOS and Linux.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod archive;
mod checksum;
mod download;
mod install;
mod source;
mod version;

#[cfg(test)]
mod test_support;

pub use archive::{MAX_EXTRACTED_BYTES, extract_linux_binary};
pub use checksum::parse_sha256sums;
pub use install::{GithubUpdater, cleanup_stale_files};
pub use source::{
    ALLOWED_REDIRECT_HOSTS, MAX_REDIRECTS, RELEASE_DOWNLOAD_PREFIX, RELEASE_REPOSITORY,
    RELEASE_TAG_PREFIX, RELEASES_LATEST_URL, ReleaseTarget, current_target, release_asset_url,
    release_checksum_url, release_page_url, target_for, validate_redirect_url,
};
pub use version::{is_newer, parse_release_tag_from_location};

/// Prefix used for every temporary file created by the updater.
pub(crate) const STAGING_PREFIX: &str = ".kestrel-update-";

/// Staging files younger than this may belong to another running instance's active download.
pub(crate) const STALE_STAGING_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Creates a unique staging path in `dir` with the updater's cleanup prefix.
pub(crate) fn unique_staging_path(dir: &Path, suffix: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    dir.join(format!(
        "{STAGING_PREFIX}{}-{nanos}-{counter}{suffix}",
        std::process::id()
    ))
}

/// Deletes a temporary file on drop unless it has been disarmed.
pub(crate) struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed
            && let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(
                error = %err,
                path = %self.path.display(),
                "could not remove temporary update file"
            );
        }
    }
}
