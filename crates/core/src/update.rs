//! Self-update contract shared between the app/UI and the updater implementation.

use std::path::PathBuf;

use async_trait::async_trait;
use tokio::sync::watch;

use crate::error::CoreResult;

/// How an available update is applied on the current platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMode {
    /// Replace the current executable in place and restart Kestrel.
    RestartInPlace,
    /// Download and verify the macOS `.dmg`, then open it in Finder and quit.
    OpenInstaller,
    /// Install location is not writable or platform has no automated flow; open the release URL.
    BrowserOnly,
}

/// A newer release discovered by the updater.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    /// Version of the available release, without the leading `v`.
    pub version: String,
    /// Human-readable GitHub release page URL.
    pub release_url: String,
    /// How this update can be installed.
    pub install: InstallMode,
}

/// A verified, downloaded update ready to be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    /// Version of the staged release, without the leading `v`.
    pub version: String,
    /// Path to the verified archive, executable or installer.
    pub path: PathBuf,
    /// How the staged update should be applied.
    pub install: InstallMode,
}

/// Progress of an in-flight update download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DownloadProgress {
    /// Number of bytes downloaded so far.
    pub received: u64,
    /// Total number of bytes announced by the server, when known.
    pub total: Option<u64>,
}

/// Result of applying a staged update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppliedUpdate {
    /// Kestrel should restart using `executable`.
    Restart {
        /// Path of the replaced executable.
        executable: PathBuf,
    },
    /// The platform installer was opened; Kestrel should quit.
    QuitForInstaller,
}

/// Checks for, downloads, verifies and applies Kestrel updates.
#[async_trait]
pub trait UpdateService: Send + Sync {
    /// Checks whether a newer official release is available.
    async fn check(&self) -> CoreResult<Option<AvailableUpdate>>;

    /// Downloads and verifies `update`, reporting progress through `progress`.
    async fn download(
        &self,
        update: &AvailableUpdate,
        progress: watch::Sender<DownloadProgress>,
    ) -> CoreResult<StagedUpdate>;

    /// Applies a previously staged update.
    fn apply(&self, staged: &StagedUpdate) -> CoreResult<AppliedUpdate>;
}
