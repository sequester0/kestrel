//! Official release targets, URL construction and redirect validation.

use kestrel_core::{CoreError, CoreResult, InstallMode};
use kestrel_provider_http::reqwest::Url;
use semver::Version;

/// GitHub repository that publishes official Kestrel releases.
pub const RELEASE_REPOSITORY: &str = "sequester0/kestrel";

/// Endpoint that redirects to the latest non-prerelease GitHub release.
pub const RELEASES_LATEST_URL: &str = "https://github.com/sequester0/kestrel/releases/latest";

/// Exact prefix of the release tag URL GitHub redirects `releases/latest` to.
pub const RELEASE_TAG_PREFIX: &str = "https://github.com/sequester0/kestrel/releases/tag/v";

/// Exact prefix of official release asset download URLs.
pub const RELEASE_DOWNLOAD_PREFIX: &str =
    "https://github.com/sequester0/kestrel/releases/download/v";

/// Name of the checksum manifest attached to every official release.
pub const CHECKSUM_ASSET_NAME: &str = "SHA256SUMS.txt";

/// Hosts allowed to serve Kestrel release downloads and their redirects.
pub const ALLOWED_REDIRECT_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Maximum number of redirects followed for an official release request.
pub const MAX_REDIRECTS: usize = 5;

/// Release asset and installation mode for one OS/architecture pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseTarget {
    /// Name of the asset attached to the GitHub release.
    pub asset_name: &'static str,
    /// How the asset is installed on this platform.
    pub install_mode: InstallMode,
    /// Exact entry inside a Linux `.tar.gz` archive, when the asset is an archive.
    pub archive_entry: Option<&'static str>,
}

/// Maps an OS/architecture pair (`std::env::consts::OS`/`ARCH` naming) to its official asset.
pub fn target_for(os: &str, arch: &str) -> Option<ReleaseTarget> {
    match (os, arch) {
        ("windows", "x86_64") => Some(ReleaseTarget {
            asset_name: "kestrel-windows-x86_64.exe",
            install_mode: InstallMode::RestartInPlace,
            archive_entry: None,
        }),
        ("linux", "x86_64") => Some(ReleaseTarget {
            asset_name: "kestrel-linux-x86_64.tar.gz",
            install_mode: InstallMode::RestartInPlace,
            archive_entry: Some("kestrel-linux-x86_64/kestrel"),
        }),
        ("linux", "aarch64") => Some(ReleaseTarget {
            asset_name: "kestrel-linux-aarch64.tar.gz",
            install_mode: InstallMode::RestartInPlace,
            archive_entry: Some("kestrel-linux-aarch64/kestrel"),
        }),
        ("macos", "aarch64") => Some(ReleaseTarget {
            asset_name: "kestrel-macos-aarch64.dmg",
            install_mode: InstallMode::OpenInstaller,
            archive_entry: None,
        }),
        ("macos", "x86_64") => Some(ReleaseTarget {
            asset_name: "kestrel-macos-x86_64.dmg",
            install_mode: InstallMode::OpenInstaller,
            archive_entry: None,
        }),
        _ => None,
    }
}

/// Returns the official release target for the currently running platform.
pub fn current_target() -> Option<ReleaseTarget> {
    target_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// Builds the official asset URL strictly from constants and a parsed SemVer version.
pub fn release_asset_url(version: &Version, asset_name: &str) -> String {
    format!("{RELEASE_DOWNLOAD_PREFIX}{version}/{asset_name}")
}

/// Builds the official `SHA256SUMS.txt` URL for `version`.
pub fn release_checksum_url(version: &Version) -> String {
    release_asset_url(version, CHECKSUM_ASSET_NAME)
}

/// Builds the human-readable GitHub release page URL for `version`.
pub fn release_page_url(version: &Version) -> String {
    format!("{RELEASE_TAG_PREFIX}{version}")
}

/// Validates a release or redirect URL against the strict allowlist.
///
/// Production only accepts HTTPS URLs on the default port, without userinfo, whose host is
/// exactly one of [`ALLOWED_REDIRECT_HOSTS`]. Unit tests additionally accept loopback HTTP URLs
/// so offline tests can exercise the download and redirect logic; there is no runtime override.
pub fn validate_redirect_url(url: &Url) -> CoreResult<()> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CoreError::Provider(format!(
            "update URL must not contain credentials: {url}"
        )));
    }
    let host = url
        .host_str()
        .ok_or_else(|| CoreError::Provider(format!("update URL has no host: {url}")))?;

    #[cfg(test)]
    if url.scheme() == "http" && is_loopback_host(host) {
        return Ok(());
    }

    if url.scheme() != "https" {
        return Err(CoreError::Provider(format!(
            "update URL must use HTTPS: {url}"
        )));
    }
    if url.port().is_some_and(|port| port != 443) {
        return Err(CoreError::Provider(format!(
            "update URL must use the default HTTPS port: {url}"
        )));
    }
    if !ALLOWED_REDIRECT_HOSTS.contains(&host) {
        return Err(CoreError::Provider(format!(
            "update URL host `{host}` is not an allowed release host"
        )));
    }
    Ok(())
}

#[cfg(test)]
fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// URL endpoints used by the updater.
///
/// Production always uses the official GitHub constants; only unit tests construct endpoints with
/// a loopback base URL.
#[derive(Debug, Clone)]
pub(crate) struct Endpoints {
    pub(crate) latest_url: Url,
    pub(crate) tag_prefix: String,
    pub(crate) download_prefix: String,
    pub(crate) release_page_prefix: String,
}

impl Endpoints {
    pub(crate) fn production() -> Self {
        Self {
            latest_url: Url::parse(RELEASES_LATEST_URL).expect("valid releases/latest URL"),
            tag_prefix: RELEASE_TAG_PREFIX.to_string(),
            download_prefix: RELEASE_DOWNLOAD_PREFIX.to_string(),
            release_page_prefix: RELEASE_TAG_PREFIX.to_string(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test_base(base: &str) -> Self {
        let base = base.trim_end_matches('/');
        Self {
            latest_url: Url::parse(&format!("{base}/{RELEASE_REPOSITORY}/releases/latest"))
                .expect("valid loopback releases/latest URL"),
            tag_prefix: format!("{base}/{RELEASE_REPOSITORY}/releases/tag/v"),
            download_prefix: format!("{base}/{RELEASE_REPOSITORY}/releases/download/v"),
            release_page_prefix: format!("{base}/{RELEASE_REPOSITORY}/releases/tag/v"),
        }
    }

    pub(crate) fn asset_url(&self, version: &Version, asset_name: &str) -> CoreResult<Url> {
        Url::parse(&format!("{}{version}/{asset_name}", self.download_prefix))
            .map_err(|err| CoreError::Internal(format!("could not build release asset URL: {err}")))
    }

    pub(crate) fn release_page_url(&self, version: &Version) -> String {
        format!("{}{version}", self.release_page_prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_official_release_targets() {
        let windows = target_for("windows", "x86_64").unwrap();
        assert_eq!(windows.asset_name, "kestrel-windows-x86_64.exe");
        assert_eq!(windows.install_mode, InstallMode::RestartInPlace);
        assert_eq!(windows.archive_entry, None);

        let linux_x64 = target_for("linux", "x86_64").unwrap();
        assert_eq!(linux_x64.asset_name, "kestrel-linux-x86_64.tar.gz");
        assert_eq!(linux_x64.install_mode, InstallMode::RestartInPlace);
        assert_eq!(
            linux_x64.archive_entry,
            Some("kestrel-linux-x86_64/kestrel")
        );

        let linux_arm = target_for("linux", "aarch64").unwrap();
        assert_eq!(linux_arm.asset_name, "kestrel-linux-aarch64.tar.gz");
        assert_eq!(linux_arm.install_mode, InstallMode::RestartInPlace);
        assert_eq!(
            linux_arm.archive_entry,
            Some("kestrel-linux-aarch64/kestrel")
        );

        let mac_arm = target_for("macos", "aarch64").unwrap();
        assert_eq!(mac_arm.asset_name, "kestrel-macos-aarch64.dmg");
        assert_eq!(mac_arm.install_mode, InstallMode::OpenInstaller);
        assert_eq!(mac_arm.archive_entry, None);

        let mac_x64 = target_for("macos", "x86_64").unwrap();
        assert_eq!(mac_x64.asset_name, "kestrel-macos-x86_64.dmg");
        assert_eq!(mac_x64.install_mode, InstallMode::OpenInstaller);
        assert_eq!(mac_x64.archive_entry, None);
    }

    #[test]
    fn unsupported_targets_return_none() {
        assert!(target_for("linux", "armv7").is_none());
        assert!(target_for("windows", "aarch64").is_none());
        assert!(target_for("freebsd", "x86_64").is_none());
        assert!(target_for("macos", "riscv64").is_none());
    }

    #[test]
    fn builds_urls_from_constants_and_version() {
        let version = Version::new(0, 2, 0);
        assert_eq!(
            release_asset_url(&version, "kestrel-windows-x86_64.exe"),
            "https://github.com/sequester0/kestrel/releases/download/v0.2.0/kestrel-windows-x86_64.exe"
        );
        assert_eq!(
            release_checksum_url(&version),
            "https://github.com/sequester0/kestrel/releases/download/v0.2.0/SHA256SUMS.txt"
        );
        assert_eq!(
            release_page_url(&version),
            "https://github.com/sequester0/kestrel/releases/tag/v0.2.0"
        );
    }

    #[test]
    fn accepts_only_allowed_https_redirect_hosts() {
        for url in [
            "https://github.com/sequester0/kestrel/releases/download/v0.2.0/file",
            "https://objects.githubusercontent.com/github-production-release-asset/123",
            "https://release-assets.githubusercontent.com/foo/bar",
            "https://github.com:443/sequester0/kestrel/releases/tag/v0.2.0",
        ] {
            let parsed = Url::parse(url).unwrap();
            assert!(
                validate_redirect_url(&parsed).is_ok(),
                "expected {url} to be accepted"
            );
        }
    }

    #[test]
    fn rejects_http_and_lookalike_hosts() {
        for url in [
            "http://github.com/sequester0/kestrel/releases/download/v0.2.0/file",
            "https://github.com.evil.com/sequester0/kestrel/releases/tag/v0.2.0",
            "https://evilgithub.com/sequester0/kestrel/releases/tag/v0.2.0",
            "https://sub.github.com/sequester0/kestrel/releases/tag/v0.2.0",
            "https://github.com@evil.com/sequester0/kestrel/releases/tag/v0.2.0",
            "ftp://github.com/sequester0/kestrel/releases/tag/v0.2.0",
        ] {
            let parsed = Url::parse(url).unwrap();
            assert!(
                validate_redirect_url(&parsed).is_err(),
                "expected {url} to be rejected"
            );
        }
    }

    #[test]
    fn rejects_userinfo_and_custom_ports() {
        for url in [
            "https://user@github.com/sequester0/kestrel/releases/tag/v0.2.0",
            "https://user:pass@github.com/sequester0/kestrel/releases/tag/v0.2.0",
            "https://github.com:8443/sequester0/kestrel/releases/tag/v0.2.0",
            "https://github.com:80/sequester0/kestrel/releases/tag/v0.2.0",
            "https://objects.githubusercontent.com:444/asset",
        ] {
            let parsed = Url::parse(url).unwrap();
            assert!(
                validate_redirect_url(&parsed).is_err(),
                "expected {url} to be rejected"
            );
        }
    }
}
