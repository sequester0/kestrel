//! Live Jenkins connection, job browsing, build listing, triggering and resource browsing.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use kestrel_core::{
    BuildDetails, BuildSummary, CiCdProvider, ConnectionProvider, CoreError, CoreResult,
    JobSummary, ResourceDetail, ResourceKind, ResourceProvider, ResourceRef, ResourceSummary,
    ServiceKind, StatusLevel, TriggerOutcome, ensure_writable,
};
use kestrel_provider_http::reqwest::{
    self, Method, StatusCode,
    header::{HOST, LOCATION},
};
use kestrel_provider_http::{
    HttpTarget, build_client_with_cookies, map_reqwest_error, map_status_error,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use uuid::Uuid;

use crate::model::{
    BuildDetailsRecord, BuildListResponse, CrumbResponse, JobListResponse, JobRecord,
};
use crate::path;

/// Label of the [`ResourceKind`] exposed by the thin resource browser.
const JOB_LABEL: &str = "Job";

/// Label of the build log target kind.
const BUILD_LABEL: &str = "Build";

/// Jenkins endpoint that starts a regular build.
const BUILD_ENDPOINT: &str = "build";

/// Jenkins endpoint that starts a parameterized build with its defaults.
const PARAMETERIZED_BUILD_ENDPOINT: &str = "buildWithParameters";

static ROOT_KINDS: LazyLock<Vec<ResourceKind>> =
    LazyLock::new(|| vec![ResourceKind::Other(JOB_LABEL.to_string())]);

/// A CSRF crumb returned by `/crumbIssuer/api/json`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Crumb {
    header: String,
    value: String,
}

/// Jenkins REST API provider.
pub struct JenkinsProvider {
    id: Uuid,
    read_only: bool,
    target: HttpTarget,
    client: reqwest::Client,
    /// Last known build number per normalized job path.
    ///
    /// [`ResourceProvider::log_target`] is synchronous, so the build number observed by
    /// [`CiCdProvider::list_jobs`] / [`CiCdProvider::list_builds`] is cached here.
    last_builds: Mutex<HashMap<String, u64>>,
}

impl JenkinsProvider {
    /// Creates a provider for an already resolved Jenkins target.
    pub fn new(id: Uuid, read_only: bool, target: HttpTarget) -> CoreResult<Self> {
        Ok(Self {
            id,
            read_only,
            target,
            client: build_client_with_cookies()?,
            last_builds: Mutex::new(HashMap::new()),
        })
    }

    /// Base URL of the Jenkins instance, without credentials.
    pub fn base_url(&self) -> &str {
        &self.target.base_url
    }

    /// Shared HTTP client, used by the log streamer.
    pub(crate) fn http_client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Resolved target (base URL, host header and optional Basic auth).
    pub(crate) fn http_target(&self) -> &HttpTarget {
        &self.target
    }

    /// Builds an authenticated request against an absolute Jenkins URL.
    fn request(&self, method: Method, url: &str) -> reqwest::RequestBuilder {
        let mut request = self
            .client
            .request(method, url)
            .header(HOST, &self.target.host_header);
        if let Some(auth) = &self.target.auth {
            request = auth.apply(request);
        }
        request
    }

    /// Performs one authenticated GET and deserializes the JSON response.
    async fn get_json<T: DeserializeOwned>(&self, url: &str) -> CoreResult<T> {
        let response = self
            .request(Method::GET, url)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        let status = response.status();
        let text = response.text().await.map_err(map_reqwest_error)?;
        if !status.is_success() {
            return Err(map_status_error(status, &text));
        }

        serde_json::from_str(&text)
            .map_err(|err| CoreError::Provider(format!("invalid JSON from the Jenkins API: {err}")))
    }

    /// Remembers the newest observed build number for a job.
    fn remember_last_build(&self, job_path: &str, number: u64) {
        let key = path::normalize_job_path(job_path);
        if key.is_empty() {
            return;
        }
        self.last_builds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, number);
    }

    /// Last known build number of a job.
    fn last_build_number(&self, job_path: &str) -> Option<u64> {
        let key = path::normalize_job_path(job_path);
        self.last_builds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .copied()
    }

    /// POSTs a build request and returns the status, `Location` and body.
    async fn post_build(
        &self,
        job_url: &str,
        endpoint: &str,
        crumb: Option<&Crumb>,
    ) -> CoreResult<(StatusCode, Option<String>, String)> {
        let url = format!("{job_url}/{endpoint}");
        let mut request = self.request(Method::POST, &url);
        if let Some(crumb) = crumb {
            request = request.header(crumb.header.as_str(), crumb.value.as_str());
        }

        let response = request.send().await.map_err(map_reqwest_error)?;
        let status = response.status();
        let queue_url = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = response.text().await.map_err(map_reqwest_error)?;

        Ok((status, queue_url, body))
    }

    /// Fetches a CSRF crumb, returning `None` when the server does not issue crumbs.
    async fn fetch_crumb(&self) -> CoreResult<Option<Crumb>> {
        let url = path::crumb_api(&self.target.base_url);
        let response = self
            .request(Method::GET, &url)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        let status = response.status();
        let text = response.text().await.map_err(map_reqwest_error)?;

        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(map_status_error(status, &text));
        }

        let response: CrumbResponse = serde_json::from_str(&text).map_err(|err| {
            CoreError::Provider(format!("invalid JSON from the Jenkins crumb issuer: {err}"))
        })?;
        Ok(Some(Crumb {
            header: response.header_name().to_string(),
            value: response.crumb,
        }))
    }
}

#[async_trait]
impl ConnectionProvider for JenkinsProvider {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Jenkins
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        let _: Value = self
            .get_json(&path::test_connection_api(&self.target.base_url))
            .await?;
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        // The shared client closes idle connections when it is dropped; the log streamer owns
        // its cancellation token and stops on its own.
        Ok(())
    }

    fn as_cicd(self: Arc<Self>) -> Option<Arc<dyn CiCdProvider>> {
        Some(self)
    }

    fn as_logs(self: Arc<Self>) -> Option<Arc<dyn kestrel_core::LogStreamProvider>> {
        Some(self)
    }

    fn as_resources(self: Arc<Self>) -> Option<Arc<dyn ResourceProvider>> {
        Some(self)
    }
}

#[async_trait]
impl CiCdProvider for JenkinsProvider {
    async fn list_jobs(&self, folder: Option<&str>) -> CoreResult<Vec<JobSummary>> {
        let response: JobListResponse = self
            .get_json(&path::jobs_api(&self.target.base_url, folder))
            .await?;
        let jobs: Vec<JobSummary> = response
            .jobs
            .into_iter()
            .map(JobRecord::into_summary)
            .collect();

        for job in &jobs {
            if let Some(number) = job.last_build {
                self.remember_last_build(&job.full_name, number);
            }
        }

        Ok(jobs)
    }

    async fn list_builds(&self, job_path: &str, limit: usize) -> CoreResult<Vec<BuildSummary>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let response: BuildListResponse = self
            .get_json(&path::builds_api(&self.target.base_url, job_path, limit))
            .await?;
        let builds: Vec<BuildSummary> = response
            .builds
            .into_iter()
            .map(|build| build.into_summary())
            .collect();

        if let Some(newest) = builds.first() {
            self.remember_last_build(job_path, newest.number);
        }

        Ok(builds)
    }

    async fn describe_build(&self, job: &str, number: u64) -> CoreResult<BuildDetails> {
        let response: BuildDetailsRecord = self
            .get_json(&path::build_details_api(&self.target.base_url, job, number))
            .await?;
        Ok(response.into_details(job))
    }

    async fn trigger_build(&self, job_path: &str) -> CoreResult<TriggerOutcome> {
        // Enforce the read-only policy before validating the path or touching the network.
        ensure_writable(self.read_only)?;

        let job_url = path::job_url(&self.target.base_url, job_path);
        let mut parameterized = false;
        let mut crumb: Option<Crumb> = None;

        loop {
            let endpoint = if parameterized {
                PARAMETERIZED_BUILD_ENDPOINT
            } else {
                BUILD_ENDPOINT
            };
            let (status, queue_url, body) =
                self.post_build(&job_url, endpoint, crumb.as_ref()).await?;

            if status.is_success() {
                return Ok(TriggerOutcome { queue_url });
            }

            // Parameterized jobs reject a plain `/build`; retry once with their defaults.
            if status == StatusCode::BAD_REQUEST && !parameterized {
                parameterized = true;
                continue;
            }

            // Jenkins with the default security realm requires a CSRF crumb. Fetch it once and
            // replay the same request.
            if status == StatusCode::FORBIDDEN
                && crumb.is_none()
                && let Some(fetched) = self.fetch_crumb().await?
            {
                crumb = Some(fetched);
                continue;
            }

            return Err(map_status_error(status, &body));
        }
    }
}

#[async_trait]
impl ResourceProvider for JenkinsProvider {
    fn root_kinds(&self) -> &[ResourceKind] {
        ROOT_KINDS.as_slice()
    }

    fn child_kinds(&self, _parent: &ResourceKind) -> &[ResourceKind] {
        &[]
    }

    async fn list(
        &self,
        kind: &ResourceKind,
        namespace: Option<&str>,
    ) -> CoreResult<Vec<ResourceSummary>> {
        if kind != &ResourceKind::Other(JOB_LABEL.to_string()) {
            return Ok(Vec::new());
        }

        let jobs = CiCdProvider::list_jobs(self, namespace).await?;
        Ok(jobs
            .into_iter()
            .map(|job| {
                let namespace = path::parent_folder(&job.full_name);
                let name = path::last_segment(&job.full_name);
                ResourceSummary {
                    reference: ResourceRef {
                        kind: ResourceKind::Other(JOB_LABEL.to_string()),
                        namespace: namespace.clone(),
                        name,
                    },
                    status: (!job.is_folder).then(|| job.status.label().to_string()),
                    level: if job.is_folder {
                        StatusLevel::Unknown
                    } else {
                        job.status.status_level()
                    },
                    detail: if job.is_folder {
                        Some("folder".to_string())
                    } else {
                        job.last_build.map(|number| format!("last build #{number}"))
                    },
                    age: None,
                    containers: Vec::new(),
                }
            })
            .collect())
    }

    async fn inspect(&self, reference: &ResourceRef) -> CoreResult<ResourceDetail> {
        if reference.kind != ResourceKind::Other(JOB_LABEL.to_string()) {
            return Err(CoreError::Unsupported(
                "Jenkins only exposes job resources for inspection",
            ));
        }

        let full_name = full_job_name(reference);
        let parent = path::parent_folder(&full_name);
        let jobs = CiCdProvider::list_jobs(self, parent.as_deref()).await?;
        let job = jobs
            .into_iter()
            .find(|candidate| candidate.full_name == full_name)
            .ok_or_else(|| {
                CoreError::Provider(format!("Jenkins job `{full_name}` was not found"))
            })?;

        let yaml = serde_json::to_string_pretty(&job)?;
        let describe = format!(
            "job: {}\nfull name: {}\nkind: {}\nstatus: {}\nlast build: {}\n",
            job.name,
            job.full_name,
            if job.is_folder { "folder" } else { "job" },
            job.status.label(),
            job.last_build
                .map(|number| format!("#{number}"))
                .unwrap_or_else(|| "none".to_string())
        );

        Ok(ResourceDetail { yaml, describe })
    }

    fn log_target(
        &self,
        reference: &ResourceRef,
        _container: Option<&str>,
    ) -> Option<kestrel_core::LogTarget> {
        if reference.kind != ResourceKind::Other(JOB_LABEL.to_string()) {
            return None;
        }

        let full_name = full_job_name(reference);
        let build_number = self.last_build_number(&full_name)?;
        Some(
            kestrel_core::LogTarget::new(build_number.to_string())
                .with_kind(ResourceKind::Other(BUILD_LABEL.to_string()))
                .with_namespace(full_name),
        )
    }
}

/// Reconstructs the full job path from a resource reference.
fn full_job_name(reference: &ResourceRef) -> String {
    match reference
        .namespace
        .as_deref()
        .map(str::trim)
        .filter(|namespace| !namespace.is_empty())
    {
        Some(namespace) => path::normalize_job_path(&format!("{namespace}/{}", reference.name)),
        None => path::normalize_job_path(&reference.name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offline(read_only: bool) -> JenkinsProvider {
        JenkinsProvider::new(
            Uuid::new_v4(),
            read_only,
            HttpTarget {
                base_url: "http://127.0.0.1:1".to_string(),
                host_header: "127.0.0.1:1".to_string(),
                auth: None,
            },
        )
        .expect("HTTP client")
    }

    fn job_reference(namespace: Option<&str>, name: &str) -> ResourceRef {
        ResourceRef {
            kind: ResourceKind::Other("Job".to_string()),
            namespace: namespace.map(str::to_string),
            name: name.to_string(),
        }
    }

    #[test]
    fn metadata_is_exposed_without_connecting() {
        let provider = offline(true);
        assert_eq!(provider.kind(), ServiceKind::Jenkins);
        assert!(provider.read_only());
        assert_ne!(provider.id(), Uuid::nil());
        assert_eq!(provider.base_url(), "http://127.0.0.1:1");
    }

    #[test]
    fn capabilities_are_advertised() {
        let provider = Arc::new(offline(false));
        assert!(provider.clone().as_cicd().is_some());
        assert!(provider.clone().as_logs().is_some());
        assert!(provider.clone().as_resources().is_some());
        assert!(provider.clone().as_sql().is_none());
        assert!(provider.clone().as_kv().is_none());
        assert!(provider.clone().as_object().is_none());
        assert!(provider.as_queue().is_none());
    }

    #[test]
    fn resource_root_is_the_job_kind() {
        let provider = offline(true);
        assert_eq!(
            ResourceProvider::root_kinds(&provider),
            &[ResourceKind::Other("Job".to_string())]
        );
        assert!(ResourceProvider::child_kinds(&provider, &ResourceKind::Namespace).is_empty());
    }

    #[tokio::test]
    async fn disconnect_is_a_noop() {
        offline(true).disconnect().await.expect("disconnect");
    }

    #[tokio::test]
    async fn trigger_is_rejected_before_networking() {
        let provider = offline(true);
        let err = provider
            .trigger_build("team/deploy")
            .await
            .expect_err("read-only connections must reject triggers");

        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
        assert_eq!(
            err.to_string(),
            "operation blocked: Connection is read-only"
        );
    }

    #[test]
    fn log_target_uses_the_cached_last_build() {
        let provider = offline(false);
        provider.remember_last_build("team/deploy", 42);

        let target = provider
            .log_target(&job_reference(Some("team"), "deploy"), None)
            .expect("cached build must produce a log target");

        assert_eq!(target.kind, Some(ResourceKind::Other("Build".to_string())));
        assert_eq!(target.namespace.as_deref(), Some("team/deploy"));
        assert_eq!(target.name, "42");
        assert_eq!(target.container, None);
    }

    #[test]
    fn log_target_ignores_unknown_jobs_and_other_kinds() {
        let provider = offline(false);
        assert!(
            provider
                .log_target(&job_reference(None, "deploy"), None)
                .is_none()
        );

        provider.remember_last_build("deploy", 1);
        let bucket = ResourceRef {
            kind: ResourceKind::Other("Bucket".to_string()),
            namespace: None,
            name: "deploy".to_string(),
        };
        assert!(provider.log_target(&bucket, None).is_none());
    }

    #[test]
    fn full_job_name_combines_namespace_and_name() {
        assert_eq!(
            full_job_name(&job_reference(Some("team/backend"), "deploy")),
            "team/backend/deploy"
        );
        assert_eq!(full_job_name(&job_reference(None, "deploy")), "deploy");
        assert_eq!(
            full_job_name(&job_reference(Some("  "), "team/deploy")),
            "team/deploy"
        );
    }
}
