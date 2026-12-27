//! HTTP client, manual redirect handling, release checking and verified downloads.

use std::path::Path;
use std::time::Duration;

use kestrel_core::{
    AvailableUpdate, CoreError, CoreResult, DownloadProgress, InstallMode, StagedUpdate,
};
use kestrel_provider_http::map_reqwest_error;
use kestrel_provider_http::reqwest::{self, Url, header::LOCATION};
use semver::Version;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use crate::checksum::{MAX_CHECKSUM_FILE_BYTES, finalize_sha256, parse_sha256sums, verify_digest};
use crate::source::{
    CHECKSUM_ASSET_NAME, Endpoints, MAX_REDIRECTS, current_target, validate_redirect_url,
};
use crate::version::{is_newer, parse_release_tag_from_location};
use crate::{TempFileGuard, unique_staging_path};

/// Maximum accepted release asset download size (512 MiB).
pub(crate) const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;

/// Timeout for establishing a connection to GitHub or its asset CDN.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Timeout for a single body read while downloading an asset.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Builds the updater's dedicated HTTP client.
///
/// There is deliberately no total request timeout: the Windows executable is close to 100 MiB
/// and slow connections must still be able to finish.
pub(crate) fn build_client(current_version: &Version) -> CoreResult<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(format!("kestrel/{current_version}"))
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());

    #[cfg(not(test))]
    {
        builder = builder.https_only(true);
    }
    #[cfg(test)]
    {
        // Loopback HTTP is only permitted by the test URL policy.
        builder = builder.no_proxy();
    }

    builder.build().map_err(map_reqwest_error)
}

/// Sends a GET request and follows at most [`MAX_REDIRECTS`] manually validated redirects.
pub(crate) async fn get_with_redirects(
    client: &reqwest::Client,
    initial: &Url,
) -> CoreResult<reqwest::Response> {
    let mut current = initial.clone();
    let mut redirects = 0usize;

    loop {
        validate_redirect_url(&current)?;
        let response = client
            .get(current.clone())
            .send()
            .await
            .map_err(map_reqwest_error)?;

        if response.status().is_redirection() {
            if redirects >= MAX_REDIRECTS {
                return Err(CoreError::Provider(format!(
                    "too many redirects (maximum {MAX_REDIRECTS})"
                )));
            }
            let location = response
                .headers()
                .get(LOCATION)
                .ok_or_else(|| {
                    CoreError::Provider("redirect response is missing a Location header".into())
                })?
                .to_str()
                .map_err(|_| {
                    CoreError::Provider("redirect Location header is not valid ASCII".into())
                })?;
            let next = current
                .join(location)
                .map_err(|err| CoreError::Provider(format!("invalid redirect URL: {err}")))?;
            validate_redirect_url(&next)?;
            current = next;
            redirects += 1;
            continue;
        }

        return Ok(response);
    }
}

async fn fetch_capped(client: &reqwest::Client, url: &Url, limit: usize) -> CoreResult<Vec<u8>> {
    let mut response = get_with_redirects(client, url).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(CoreError::Provider(format!(
            "request for {url} failed with HTTP {}",
            status.as_u16()
        )));
    }
    if let Some(length) = response.content_length()
        && length > limit as u64
    {
        return Err(CoreError::Provider(format!(
            "response from {url} exceeds the {limit}-byte limit"
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(map_reqwest_error)? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(CoreError::Provider(format!(
                "response from {url} exceeds the {limit}-byte limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Checks the official release feed and reports whether a newer version is available.
pub(crate) async fn check(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    current_version: &Version,
    current_exe: &Path,
    cache_dir: &Path,
) -> CoreResult<Option<AvailableUpdate>> {
    let response = client
        .get(endpoints.latest_url.clone())
        .send()
        .await
        .map_err(map_reqwest_error)?;
    let status = response.status();
    if !status.is_redirection() {
        return Err(CoreError::Provider(format!(
            "GitHub releases/latest returned HTTP {} instead of a redirect",
            status.as_u16()
        )));
    }
    let location = response
        .headers()
        .get(LOCATION)
        .ok_or_else(|| {
            CoreError::Provider(
                "GitHub releases/latest redirect is missing a Location header".into(),
            )
        })?
        .to_str()
        .map_err(|_| CoreError::Provider("redirect Location header is not valid ASCII".into()))?;

    let resolved = endpoints
        .latest_url
        .join(location)
        .map_err(|err| CoreError::Provider(format!("invalid release redirect URL: {err}")))?;
    validate_redirect_url(&resolved)?;
    let latest = parse_release_tag_from_location(resolved.as_str(), &endpoints.tag_prefix)?;

    if !is_newer(&latest, current_version) {
        return Ok(None);
    }

    let mut install = match current_target() {
        Some(target) => target.install_mode,
        None => InstallMode::BrowserOnly,
    };
    if install == InstallMode::RestartInPlace
        && !crate::install::install_dir_writable_for(current_exe)
    {
        install = InstallMode::BrowserOnly;
    }
    if install == InstallMode::OpenInstaller && !crate::install::cache_dir_writable_for(cache_dir) {
        install = InstallMode::BrowserOnly;
    }

    Ok(Some(AvailableUpdate {
        version: latest.to_string(),
        release_url: endpoints.release_page_url(&latest),
        install,
    }))
}

/// Parameters for downloading and verifying one release asset.
pub(crate) struct DownloadSpec<'a> {
    pub(crate) current_exe: &'a Path,
    pub(crate) cache_dir: &'a Path,
    pub(crate) version: &'a Version,
    pub(crate) asset_name: &'a str,
    pub(crate) install_mode: InstallMode,
    pub(crate) progress: watch::Sender<DownloadProgress>,
}

/// Downloads and verifies an update asset, optionally overriding the current platform target.
pub(crate) async fn download(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    spec: DownloadSpec<'_>,
) -> CoreResult<StagedUpdate> {
    let DownloadSpec {
        current_exe,
        cache_dir,
        version,
        asset_name,
        install_mode,
        progress,
    } = spec;
    let checksum_url = endpoints.asset_url(version, CHECKSUM_ASSET_NAME)?;
    let checksum_body = fetch_capped(client, &checksum_url, MAX_CHECKSUM_FILE_BYTES).await?;
    let checksum_text = std::str::from_utf8(&checksum_body).map_err(|err| {
        CoreError::Provider(format!("{CHECKSUM_ASSET_NAME} is not valid UTF-8: {err}"))
    })?;
    let expected_digest = parse_sha256sums(checksum_text, asset_name)?;

    let asset_url = endpoints.asset_url(version, asset_name)?;
    let mut response = get_with_redirects(client, &asset_url).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(CoreError::Provider(format!(
            "download of {asset_name} failed with HTTP {}",
            status.as_u16()
        )));
    }

    let total = response.content_length();
    if let Some(total) = total
        && total > MAX_ASSET_BYTES
    {
        return Err(CoreError::Provider(format!(
            "release asset {asset_name} is {total} bytes, above the {MAX_ASSET_BYTES}-byte limit"
        )));
    }

    let staging_dir = match install_mode {
        InstallMode::RestartInPlace => crate::install::install_dir(current_exe)?,
        InstallMode::OpenInstaller => {
            tokio::fs::create_dir_all(cache_dir).await?;
            cache_dir.to_path_buf()
        }
        InstallMode::BrowserOnly => {
            return Err(CoreError::Unsupported(
                "browser-only updates must be downloaded from the release page",
            ));
        }
    };

    let temp_path = unique_staging_path(&staging_dir, &format!("-{asset_name}"));
    let mut guard = TempFileGuard::new(temp_path.clone());
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(guard.path())
        .await?;

    let _ = progress.send_replace(DownloadProgress { received: 0, total });

    let mut hasher = Sha256::new();
    let mut received = 0u64;
    while let Some(chunk) = response.chunk().await.map_err(map_reqwest_error)? {
        received = received.checked_add(chunk.len() as u64).ok_or_else(|| {
            CoreError::Provider(format!("release asset {asset_name} size overflow"))
        })?;
        if received > MAX_ASSET_BYTES {
            return Err(CoreError::Provider(format!(
                "release asset {asset_name} exceeded the {MAX_ASSET_BYTES}-byte limit"
            )));
        }
        file.write_all(&chunk).await?;
        hasher.update(chunk.as_ref());
        let _ = progress.send_replace(DownloadProgress { received, total });
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);

    if let Some(expected_length) = total
        && received != expected_length
    {
        return Err(CoreError::Provider(format!(
            "download of {asset_name} was truncated: expected {expected_length} bytes, received {received}"
        )));
    }

    let actual_digest = finalize_sha256(hasher);
    verify_digest(&actual_digest, &expected_digest)?;

    guard.disarm();
    Ok(StagedUpdate {
        version: version.to_string(),
        path: temp_path,
        install: install_mode,
    })
}

/// Removes the unique temporary download path from a staging directory, if present.
#[cfg(test)]
pub(crate) fn staging_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(crate::STAGING_PREFIX))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::STAGING_PREFIX;
    use crate::source::{RELEASE_REPOSITORY, current_target};
    use crate::test_support::{TestResponse, start_server};
    use kestrel_provider_http::reqwest::StatusCode;
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    fn sha256_hex(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        finalize_sha256(hasher)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn releases_latest_path() -> String {
        format!("/{RELEASE_REPOSITORY}/releases/latest")
    }

    fn checksum_path(version: &str) -> String {
        format!("/{RELEASE_REPOSITORY}/releases/download/v{version}/SHA256SUMS.txt")
    }

    fn asset_path(version: &str, asset: &str) -> String {
        format!("/{RELEASE_REPOSITORY}/releases/download/v{version}/{asset}")
    }

    fn test_updater(version: &str, exe: &Path, cache: &Path, base: &str) -> crate::GithubUpdater {
        crate::GithubUpdater::with_endpoints(version, exe, cache, Endpoints::for_test_base(base))
            .unwrap()
    }

    #[tokio::test]
    async fn check_returns_newer_update_and_does_not_follow_latest_automatically() {
        let tag_version = "0.9.0";
        let server_holder = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let holder = std::sync::Arc::clone(&server_holder);
        let latest_path = releases_latest_path();
        let tag_path = format!("/{RELEASE_REPOSITORY}/releases/tag/v{tag_version}");
        let server = start_server(move |path| {
            if path == latest_path {
                let base = holder.lock().unwrap().clone();
                TestResponse::redirect(&format!(
                    "{base}/{RELEASE_REPOSITORY}/releases/tag/v{tag_version}"
                ))
            } else if path == tag_path {
                TestResponse::ok(b"unexpected follow".to_vec())
            } else {
                TestResponse::status(404)
            }
        })
        .await;
        *server_holder.lock().unwrap() = server.base_url.clone();

        let temp = TempDir::new().unwrap();
        let exe = temp.path().join("kestrel");
        std::fs::write(&exe, b"old").unwrap();
        let cache = temp.path().join("cache");
        let updater = test_updater("0.1.0", &exe, &cache, &server.base_url);

        let update = updater.check().await.unwrap().expect("update available");
        assert_eq!(update.version, "0.9.0");
        assert_eq!(
            update.release_url,
            format!(
                "{}/{RELEASE_REPOSITORY}/releases/tag/v0.9.0",
                server.base_url
            )
        );
        let expected_install = current_target().unwrap().install_mode;
        assert_eq!(update.install, expected_install);

        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "must not automatically follow redirect");
        assert_eq!(requests[0].path, releases_latest_path());
        assert_eq!(
            requests[0].headers.get("user-agent").map(String::as_str),
            Some("kestrel/0.1.0")
        );
    }

    #[tokio::test]
    async fn check_returns_none_for_equal_and_older_versions() {
        for tag in ["v0.1.0", "v0.0.9"] {
            let base_holder = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            let holder = std::sync::Arc::clone(&base_holder);
            let tag = tag.to_string();
            let latest_path = releases_latest_path();
            let server = start_server(move |path| {
                if path == latest_path {
                    let base = holder.lock().unwrap().clone();
                    TestResponse::redirect(&format!(
                        "{base}/{RELEASE_REPOSITORY}/releases/tag/{tag}"
                    ))
                } else {
                    TestResponse::status(404)
                }
            })
            .await;
            *base_holder.lock().unwrap() = server.base_url.clone();

            let temp = TempDir::new().unwrap();
            let exe = temp.path().join("kestrel");
            std::fs::write(&exe, b"old").unwrap();
            let updater = test_updater("0.1.0", &exe, &temp.path().join("cache"), &server.base_url);
            assert!(updater.check().await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn check_rejects_prerelease_and_wrong_repository_redirects() {
        for location_path in [
            format!("/{RELEASE_REPOSITORY}/releases/tag/v0.9.0-pre"),
            "/evil/kestrel/releases/tag/v9.9.9".to_string(),
        ] {
            let base_holder = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            let holder = std::sync::Arc::clone(&base_holder);
            let location_path_arc = std::sync::Arc::new(location_path);
            let location_path = std::sync::Arc::clone(&location_path_arc);
            let latest_path = releases_latest_path();
            let server = start_server(move |path| {
                if path == latest_path {
                    let base = holder.lock().unwrap().clone();
                    TestResponse::redirect(&format!("{base}{}", location_path))
                } else {
                    TestResponse::status(404)
                }
            })
            .await;
            *base_holder.lock().unwrap() = server.base_url.clone();

            let temp = TempDir::new().unwrap();
            let exe = temp.path().join("kestrel");
            std::fs::write(&exe, b"old").unwrap();
            let updater = test_updater("0.1.0", &exe, &temp.path().join("cache"), &server.base_url);
            assert!(updater.check().await.is_err());
        }
    }

    #[tokio::test]
    async fn check_downgrades_unwritable_install_dir_to_browser_only() {
        let base_holder = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let holder = std::sync::Arc::clone(&base_holder);
        let latest_path = releases_latest_path();
        let server = start_server(move |path| {
            if path == latest_path {
                let base = holder.lock().unwrap().clone();
                TestResponse::redirect(&format!("{base}/{RELEASE_REPOSITORY}/releases/tag/v0.9.0"))
            } else {
                TestResponse::status(404)
            }
        })
        .await;
        *base_holder.lock().unwrap() = server.base_url.clone();

        let temp = TempDir::new().unwrap();
        let blocker = temp.path().join("not-a-directory");
        std::fs::write(&blocker, b"file").unwrap();
        let exe = blocker.join("kestrel");
        let cache = blocker.join("cache");
        let updater = test_updater("0.1.0", &exe, &cache, &server.base_url);
        let update = updater.check().await.unwrap().expect("update available");
        assert_eq!(update.install, InstallMode::BrowserOnly);
    }

    #[tokio::test]
    async fn download_streams_verified_asset_and_reports_progress() {
        let temp = TempDir::new().unwrap();
        let exe = temp.path().join("kestrel");
        std::fs::write(&exe, b"old").unwrap();
        let cache = temp.path().join("cache");
        let target = current_target().unwrap();
        let version = "0.9.0";
        let body = b"verified-update-bytes-0123456789".to_vec();
        let checksum_body = format!("{}  {}\n", sha256_hex(&body), target.asset_name);
        let checksum_body = std::sync::Arc::new(checksum_body);
        let asset_body = std::sync::Arc::new(body.clone());
        let checksum = std::sync::Arc::clone(&checksum_body);
        let asset = std::sync::Arc::clone(&asset_body);
        let checksum_route = checksum_path(version);
        let asset_route = asset_path(version, target.asset_name);
        let server = start_server(move |path| {
            if path == checksum_route {
                TestResponse::ok(checksum.as_bytes().to_vec())
            } else if path == asset_route {
                let chunk_size = 6;
                let chunks: Vec<Vec<u8>> = asset.chunks(chunk_size).map(<[u8]>::to_vec).collect();
                TestResponse::ok(Vec::new()).chunks(chunks)
            } else {
                TestResponse::status(404)
            }
        })
        .await;

        let updater = test_updater("0.1.0", &exe, &cache, &server.base_url);
        let update = AvailableUpdate {
            version: version.to_string(),
            release_url: "unused".to_string(),
            install: target.install_mode,
        };
        let (progress_tx, progress_rx) = watch::channel(DownloadProgress::default());
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_clone = std::sync::Arc::clone(&observed);
        let mut collector_rx = progress_rx.clone();
        let collector = tokio::spawn(async move {
            if collector_rx.changed().await.is_ok() {
                observed_clone.lock().unwrap().push(*collector_rx.borrow());
            }
            while collector_rx.changed().await.is_ok() {
                observed_clone.lock().unwrap().push(*collector_rx.borrow());
            }
        });

        let staged = updater.download(&update, progress_tx).await.unwrap();
        let _ = collector.await;
        assert_eq!(staged.version, version);
        assert_eq!(staged.install, target.install_mode);
        assert_eq!(std::fs::read(&staged.path).unwrap(), body);
        assert!(
            staged
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(STAGING_PREFIX)
        );
        let staging_dir = match staged.install {
            InstallMode::RestartInPlace => exe.parent().unwrap(),
            InstallMode::OpenInstaller => cache.as_path(),
            InstallMode::BrowserOnly => unreachable!("downloaded update is never browser-only"),
        };
        assert_eq!(staging_files(staging_dir).len(), 1);

        let progress = *progress_rx.borrow();
        assert_eq!(progress.received, body.len() as u64);
        assert_eq!(progress.total, Some(body.len() as u64));
        let observed = observed.lock().unwrap();
        assert!(!observed.is_empty(), "progress updates should be observed");
        assert!(
            observed
                .windows(2)
                .all(|pair| pair[0].received <= pair[1].received),
            "progress should be monotonic"
        );
        assert!(
            observed.iter().any(|p| p.received == body.len() as u64),
            "final progress should be observed"
        );

        let requests = server.requests.lock().unwrap();
        assert!(requests.iter().all(
            |request| request.headers.get("user-agent").map(String::as_str)
                == Some("kestrel/0.1.0")
        ));
        assert!(
            requests
                .iter()
                .any(|request| request.path == checksum_path(version))
        );
        assert!(
            requests
                .iter()
                .any(|request| request.path == asset_path(version, target.asset_name))
        );
    }

    #[tokio::test]
    async fn download_follows_valid_redirects_within_limit() {
        let temp = TempDir::new().unwrap();
        let exe = temp.path().join("kestrel");
        std::fs::write(&exe, b"old").unwrap();
        let cache = temp.path().join("cache");
        let target = current_target().unwrap();
        let version = "0.9.0";
        let body = b"redirected-content".to_vec();
        let checksum_body = format!("{}  {}\n", sha256_hex(&body), target.asset_name);
        let checksum = std::sync::Arc::new(checksum_body);
        let asset_body = std::sync::Arc::new(body.clone());
        let checksum_route = checksum_path(version);
        let asset_route = asset_path(version, target.asset_name);
        let checksum = std::sync::Arc::clone(&checksum);
        let server = start_server(move |path| {
            if path == checksum_route {
                TestResponse::ok(checksum.as_bytes().to_vec())
            } else if path == asset_route {
                TestResponse::redirect(&format!("{asset_route}/hop/1"))
            } else if path == format!("{asset_route}/hop/1") {
                TestResponse::redirect(&format!("{asset_route}/hop/2"))
            } else if path == format!("{asset_route}/hop/2") {
                TestResponse::ok((*asset_body).clone())
            } else {
                TestResponse::status(404)
            }
        })
        .await;

        let updater = test_updater("0.1.0", &exe, &cache, &server.base_url);
        let update = AvailableUpdate {
            version: version.to_string(),
            release_url: "unused".to_string(),
            install: target.install_mode,
        };
        let (tx, _rx) = watch::channel(DownloadProgress::default());
        let staged = updater.download(&update, tx).await.unwrap();
        assert_eq!(std::fs::read(&staged.path).unwrap(), body);
    }

    #[tokio::test]
    async fn get_with_redirects_rejects_more_than_five_redirects() {
        let client = build_client(&Version::new(0, 1, 0)).unwrap();

        // Exactly five redirects and then a 200 response is accepted.
        let terminal_base = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let terminal_holder = std::sync::Arc::clone(&terminal_base);
        let terminal = start_server(move |path| {
            if path == "/start" {
                let base = terminal_holder.lock().unwrap().clone();
                TestResponse::redirect(&format!("{base}/hop/1"))
            } else if let Some(rest) = path.strip_prefix("/hop/") {
                let hop: usize = rest.parse().unwrap_or(0);
                if hop < 5 {
                    let base = terminal_holder.lock().unwrap().clone();
                    TestResponse::redirect(&format!("{base}/hop/{}", hop + 1))
                } else {
                    TestResponse::ok(b"five redirects".to_vec())
                }
            } else {
                TestResponse::status(404)
            }
        })
        .await;
        *terminal_base.lock().unwrap() = terminal.base_url.clone();
        let five_redirects = Url::parse(&format!("{}/start", terminal.base_url)).unwrap();
        let response = get_with_redirects(&client, &five_redirects).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let terminal_request_count = terminal.requests.lock().unwrap().len();
        assert_eq!(terminal_request_count, 6);
        // Six redirects (start -> hop/1 -> ... -> hop/6) exceeds the limit.
        let too_many_base = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let too_many_holder = std::sync::Arc::clone(&too_many_base);
        let too_many = start_server(move |path| {
            let base = too_many_holder.lock().unwrap().clone();
            if path == "/start" {
                TestResponse::redirect(&format!("{base}/hop/1"))
            } else if let Some(rest) = path.strip_prefix("/hop/") {
                let hop: usize = rest.parse().unwrap_or(0);
                TestResponse::redirect(&format!("{base}/hop/{}", hop + 1))
            } else {
                TestResponse::status(404)
            }
        })
        .await;
        *too_many_base.lock().unwrap() = too_many.base_url.clone();
        let too_many_url = Url::parse(&format!("{}/start", too_many.base_url)).unwrap();
        assert!(get_with_redirects(&client, &too_many_url).await.is_err());
    }

    #[tokio::test]
    async fn download_rejects_checksum_mismatch_and_leaves_no_temp_file() {
        let temp = TempDir::new().unwrap();
        let exe = temp.path().join("kestrel");
        std::fs::write(&exe, b"old").unwrap();
        let cache = temp.path().join("cache");
        let target = current_target().unwrap();
        let version = "0.9.0";
        let body = b"tampered-content".to_vec();
        let wrong_sum = format!(
            "{}  {}\n",
            sha256_hex(b"different-content"),
            target.asset_name
        );
        let checksum = std::sync::Arc::new(wrong_sum);
        let asset_body = std::sync::Arc::new(body);
        let checksum_route = checksum_path(version);
        let asset_route = asset_path(version, target.asset_name);
        let checksum = std::sync::Arc::clone(&checksum);
        let server = start_server(move |path| {
            if path == checksum_route {
                TestResponse::ok(checksum.as_bytes().to_vec())
            } else if path == asset_route {
                TestResponse::ok((*asset_body).clone())
            } else {
                TestResponse::status(404)
            }
        })
        .await;

        let updater = test_updater("0.1.0", &exe, &cache, &server.base_url);
        let update = AvailableUpdate {
            version: version.to_string(),
            release_url: "unused".to_string(),
            install: target.install_mode,
        };
        let (tx, _rx) = watch::channel(DownloadProgress::default());
        let err = updater.download(&update, tx).await.unwrap_err();
        assert!(err.to_string().contains("checksum"));
        assert!(staging_files(temp.path()).is_empty());
    }

    #[tokio::test]
    async fn download_rejects_truncated_body_and_leaves_no_temp_file() {
        let temp = TempDir::new().unwrap();
        let exe = temp.path().join("kestrel");
        std::fs::write(&exe, b"old").unwrap();
        let cache = temp.path().join("cache");
        let target = current_target().unwrap();
        let version = "0.9.0";
        let body = b"short".to_vec();
        let checksum_body = format!("{}  {}\n", sha256_hex(&body), target.asset_name);
        let checksum = std::sync::Arc::new(checksum_body);
        let asset_body = std::sync::Arc::new(body);
        let checksum_route = checksum_path(version);
        let asset_route = asset_path(version, target.asset_name);
        let checksum = std::sync::Arc::clone(&checksum);
        let server = start_server(move |path| {
            if path == checksum_route {
                TestResponse::ok(checksum.as_bytes().to_vec())
            } else if path == asset_route {
                TestResponse::ok((*asset_body).clone()).declared_content_length(100)
            } else {
                TestResponse::status(404)
            }
        })
        .await;

        let updater = test_updater("0.1.0", &exe, &cache, &server.base_url);
        let update = AvailableUpdate {
            version: version.to_string(),
            release_url: "unused".to_string(),
            install: target.install_mode,
        };
        let (tx, _rx) = watch::channel(DownloadProgress::default());
        assert!(updater.download(&update, tx).await.is_err());
        assert!(staging_files(temp.path()).is_empty());
    }

    #[tokio::test]
    async fn download_rejects_oversized_body_and_leaves_no_temp_file() {
        let temp = TempDir::new().unwrap();
        let exe = temp.path().join("kestrel");
        std::fs::write(&exe, b"old").unwrap();
        let cache = temp.path().join("cache");
        let target = current_target().unwrap();
        let version = "0.9.0";
        let checksum_body = format!("{}  {}\n", "a".repeat(64), target.asset_name);
        let checksum = std::sync::Arc::new(checksum_body);
        let checksum_route = checksum_path(version);
        let asset_route = asset_path(version, target.asset_name);
        let checksum = std::sync::Arc::clone(&checksum);
        let server = start_server(move |path| {
            if path == checksum_route {
                TestResponse::ok(checksum.as_bytes().to_vec())
            } else if path == asset_route {
                TestResponse::ok(Vec::new()).declared_content_length(MAX_ASSET_BYTES + 1)
            } else {
                TestResponse::status(404)
            }
        })
        .await;

        let updater = test_updater("0.1.0", &exe, &cache, &server.base_url);
        let update = AvailableUpdate {
            version: version.to_string(),
            release_url: "unused".to_string(),
            install: target.install_mode,
        };
        let (tx, _rx) = watch::channel(DownloadProgress::default());
        let err = updater.download(&update, tx).await.unwrap_err();
        assert!(err.to_string().contains("exceeded") || err.to_string().contains("above"));
        assert!(staging_files(temp.path()).is_empty());
    }

    #[tokio::test]
    async fn download_installer_stages_dmg_in_cache_dir() {
        let temp = TempDir::new().unwrap();
        let exe = temp.path().join("kestrel");
        std::fs::write(&exe, b"old").unwrap();
        let cache = temp.path().join("cache");
        let asset_name = "kestrel-macos-aarch64.dmg";
        let version = "0.9.0";
        let body = b"fake-dmg-bytes".to_vec();
        let checksum_body = format!("{} *{}\n", sha256_hex(&body), asset_name);
        let checksum = std::sync::Arc::new(checksum_body);
        let asset_body = std::sync::Arc::new(body.clone());
        let checksum_route = checksum_path(version);
        let asset_route = asset_path(version, asset_name);
        let checksum = std::sync::Arc::clone(&checksum);
        let server = start_server(move |path| {
            if path == checksum_route {
                TestResponse::ok(checksum.as_bytes().to_vec())
            } else if path == asset_route {
                TestResponse::ok((*asset_body).clone())
            } else {
                TestResponse::status(404)
            }
        })
        .await;

        let updater = test_updater("0.1.0", &exe, &cache, &server.base_url);
        let version = Version::new(0, 9, 0);
        let (tx, _rx) = watch::channel(DownloadProgress::default());
        let staged = download(
            updater.client(),
            updater.endpoints(),
            DownloadSpec {
                current_exe: &exe,
                cache_dir: &cache,
                version: &version,
                asset_name,
                install_mode: InstallMode::OpenInstaller,
                progress: tx,
            },
        )
        .await
        .unwrap();
        assert_eq!(staged.path.parent().unwrap(), cache.as_path());
        assert_eq!(std::fs::read(&staged.path).unwrap(), body);
        assert!(
            staged
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(".dmg")
        );
        assert!(staging_files(temp.path()).is_empty());
        assert_eq!(staging_files(&cache).len(), 1);
    }
}
