//! Demo Jenkins CI server with folders, build history and streaming console logs.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use kestrel_core::provider::mpsc;
use kestrel_core::{
    AuthMethod, BuildStatus, BuildSummary, CiCdProvider, ConnectionProfile, ConnectionProvider,
    CoreError, CoreResult, Environment, JobSummary, LogLine, LogRequest, LogStreamProvider,
    LogTarget, ProviderFactory, ResourceDetail, ResourceKind, ResourceProvider, ResourceRef,
    ResourceSummary, SecretKey, SecretStore, ServiceKind, StatusLevel, TriggerOutcome,
    ensure_writable,
};
use uuid::Uuid;

/// Label of the thin resource browser kind.
const JOB_LABEL: &str = "Job";

/// Label of the build log target kind.
const BUILD_LABEL: &str = "Build";

/// Interval between live build console lines.
const LOG_INTERVAL: Duration = Duration::from_millis(200);

/// Lines emitted immediately for a snapshot (`follow = false`) stream.
const SNAPSHOT_LINES: usize = 48;

/// Channel capacity between the demo producer and the log panel.
const LOG_CHANNEL_CAPACITY: usize = 1024;

static ROOT_KINDS: LazyLock<Vec<ResourceKind>> =
    LazyLock::new(|| vec![ResourceKind::Other(JOB_LABEL.to_string())]);

/// One job with its recent builds.
#[derive(Debug, Clone)]
struct DemoJob {
    summary: JobSummary,
    builds: Vec<BuildSummary>,
}

/// In-memory Jenkins state.
#[derive(Debug)]
struct DemoJenkinsState {
    jobs: BTreeMap<String, DemoJob>,
    next_queue_item: u64,
}

impl DemoJenkinsState {
    fn seeded() -> Self {
        let mut state = Self {
            jobs: BTreeMap::new(),
            next_queue_item: 4_200,
        };
        state.insert_folder("backend");
        state.insert_folder("infra");

        state.insert_job("backend/api", BuildStatus::Success, Some(128), 12);
        state.insert_job("backend/billing-sync", BuildStatus::Running, Some(14), 8);
        state.insert_job(
            "backend/payments-worker",
            BuildStatus::Failure,
            Some(57),
            10,
        );
        state.insert_job("backend/web", BuildStatus::Unstable, Some(203), 12);

        state.insert_job("infra/terraform-plan", BuildStatus::Success, Some(33), 10);
        state.insert_job("infra/deploy-prod", BuildStatus::Unstable, Some(12), 8);
        state.insert_job("infra/rotate-secrets", BuildStatus::Failure, Some(4), 4);
        state.insert_job("infra/nightly-snapshot", BuildStatus::Running, Some(88), 10);
        state
    }

    fn insert_folder(&mut self, full_name: &str) {
        self.jobs.insert(
            full_name.to_string(),
            DemoJob {
                summary: JobSummary {
                    name: last_segment(full_name),
                    full_name: full_name.to_string(),
                    is_folder: true,
                    status: BuildStatus::Unknown,
                    last_build: None,
                },
                builds: Vec::new(),
            },
        );
    }

    fn insert_job(
        &mut self,
        full_name: &str,
        status: BuildStatus,
        last_build: Option<u64>,
        build_count: usize,
    ) {
        let builds = last_build
            .map(|number| seed_builds(number, status, build_count))
            .unwrap_or_default();
        self.jobs.insert(
            full_name.to_string(),
            DemoJob {
                summary: JobSummary {
                    name: last_segment(full_name),
                    full_name: full_name.to_string(),
                    is_folder: false,
                    status,
                    last_build,
                },
                builds,
            },
        );
    }
}

fn seed_builds(last_build: u64, current: BuildStatus, count: usize) -> Vec<BuildSummary> {
    (0..count)
        .map(|index| {
            let number = last_build.saturating_sub(index as u64);
            let status = if index == 0 {
                current
            } else {
                older_status(index)
            };
            let building = index == 0 && status == BuildStatus::Running;
            BuildSummary {
                number,
                status,
                building,
                timestamp_ms: Some(1_796_700_000_000_i64 - index as i64 * 3_600_000),
                duration_ms: if building {
                    None
                } else {
                    Some(42_000 + (index as u64 * 7_300) % 180_000)
                },
                display_name: Some(format!("#{number}")),
            }
        })
        .collect()
}

fn older_status(index: usize) -> BuildStatus {
    match index % 6 {
        3 => BuildStatus::Unstable,
        5 => BuildStatus::Failure,
        _ => BuildStatus::Success,
    }
}

/// Trims and collapses a Jenkins job path (`/backend//api/` -> `backend/api`).
fn normalize_job_path(job_path: &str) -> String {
    job_path
        .split('/')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

fn last_segment(job_path: &str) -> String {
    normalize_job_path(job_path)
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string()
}

fn parent_folder(job_path: &str) -> Option<String> {
    normalize_job_path(job_path)
        .rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
        .filter(|parent| !parent.is_empty())
}

/// Lock helper that ignores poisoning.
fn lock_state(state: &Mutex<DemoJenkinsState>) -> std::sync::MutexGuard<'_, DemoJenkinsState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Demo Jenkins connection.
struct DemoJenkinsConnection {
    id: Uuid,
    read_only: bool,
    state: Arc<Mutex<DemoJenkinsState>>,
}

impl DemoJenkinsConnection {
    fn full_job_name(reference: &ResourceRef) -> String {
        match reference
            .namespace
            .as_deref()
            .map(str::trim)
            .filter(|namespace| !namespace.is_empty())
        {
            Some(namespace) => normalize_job_path(&format!("{namespace}/{}", reference.name)),
            None => normalize_job_path(&reference.name),
        }
    }
}

#[async_trait]
impl ConnectionProvider for DemoJenkinsConnection {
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
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        Ok(())
    }

    fn as_cicd(self: Arc<Self>) -> Option<Arc<dyn CiCdProvider>> {
        Some(self)
    }

    fn as_logs(self: Arc<Self>) -> Option<Arc<dyn LogStreamProvider>> {
        Some(self)
    }

    fn as_resources(self: Arc<Self>) -> Option<Arc<dyn ResourceProvider>> {
        Some(self)
    }
}

#[async_trait]
impl CiCdProvider for DemoJenkinsConnection {
    async fn list_jobs(&self, folder: Option<&str>) -> CoreResult<Vec<JobSummary>> {
        let folder = folder.map(normalize_job_path).unwrap_or_default();
        let state = lock_state(&self.state);
        Ok(state
            .jobs
            .values()
            .filter(|job| parent_folder(&job.summary.full_name).unwrap_or_default() == folder)
            .map(|job| job.summary.clone())
            .collect())
    }

    async fn list_builds(&self, job_path: &str, limit: usize) -> CoreResult<Vec<BuildSummary>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let job_path = normalize_job_path(job_path);
        let state = lock_state(&self.state);
        let job = state.jobs.get(&job_path).ok_or_else(|| {
            CoreError::Provider(format!("Jenkins job `{job_path}` was not found"))
        })?;
        Ok(job.builds.iter().take(limit).cloned().collect())
    }

    async fn trigger_build(&self, job_path: &str) -> CoreResult<TriggerOutcome> {
        ensure_writable(self.read_only)?;

        let job_path = normalize_job_path(job_path);
        let mut state = lock_state(&self.state);
        let is_folder = state
            .jobs
            .get(&job_path)
            .ok_or_else(|| CoreError::Provider(format!("Jenkins job `{job_path}` was not found")))?
            .summary
            .is_folder;
        if is_folder {
            return Err(CoreError::Provider(format!(
                "Jenkins folder `{job_path}` is not a buildable job"
            )));
        }

        state.next_queue_item += 1;
        let queue_item = state.next_queue_item;
        let job = state.jobs.get_mut(&job_path).expect("job was found above");
        let next_number = job.summary.last_build.unwrap_or(0) + 1;
        let build = BuildSummary {
            number: next_number,
            status: BuildStatus::Running,
            building: true,
            timestamp_ms: Some(1_796_760_000_000_i64 + queue_item as i64 * 1_000),
            duration_ms: None,
            display_name: Some(format!("#{next_number}")),
        };
        job.builds.insert(0, build);
        job.summary.last_build = Some(next_number);
        job.summary.status = BuildStatus::Running;

        Ok(TriggerOutcome {
            queue_url: Some(format!("queue/item/{queue_item}")),
        })
    }
}

#[async_trait]
impl LogStreamProvider for DemoJenkinsConnection {
    async fn stream_logs(
        &self,
        request: LogRequest,
    ) -> CoreResult<mpsc::Receiver<CoreResult<LogLine>>> {
        let LogRequest {
            target,
            follow,
            cancel,
            ..
        } = request;
        if let Some(kind) = &target.kind
            && kind != &ResourceKind::Other(BUILD_LABEL.to_string())
        {
            return Err(CoreError::Unsupported(
                "Jenkins logs are only available for builds",
            ));
        }
        let job_path = target
            .namespace
            .as_deref()
            .map(str::trim)
            .filter(|namespace| !namespace.is_empty())
            .ok_or_else(|| {
                CoreError::InvalidProfile("Jenkins log target is missing the job path".to_string())
            })?;
        let build_number: u64 = target.name.trim().parse().map_err(|_| {
            CoreError::InvalidProfile(format!(
                "Jenkins build number `{}` is not a number",
                target.name
            ))
        })?;

        let outcome = {
            let state = lock_state(&self.state);
            state
                .jobs
                .get(&normalize_job_path(job_path))
                .and_then(|job| {
                    job.builds
                        .iter()
                        .find(|build| build.number == build_number)
                        .map(|build| build.status)
                })
                .unwrap_or(BuildStatus::Unknown)
        };

        let job_path = normalize_job_path(job_path);
        let (sender, receiver) = mpsc::channel(LOG_CHANNEL_CAPACITY);
        tokio::spawn(async move {
            let mut index = 0_usize;
            if !follow {
                for _ in 0..SNAPSHOT_LINES {
                    let line = build_log_line(&job_path, build_number, outcome, index);
                    if sender.send(Ok(line)).await.is_err() {
                        return;
                    }
                    index += 1;
                }
                return;
            }

            loop {
                if cancel.is_cancelled() {
                    return;
                }
                let line = build_log_line(&job_path, build_number, outcome, index);
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    result = sender.send(Ok(line)) => {
                        if result.is_err() {
                            return;
                        }
                    }
                }
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(LOG_INTERVAL) => {}
                }
                index += 1;
            }
        });

        Ok(receiver)
    }
}

/// One realistic Jenkins pipeline console line.
fn build_log_line(
    job_path: &str,
    build_number: u64,
    outcome: BuildStatus,
    index: usize,
) -> LogLine {
    let outcome = match outcome {
        BuildStatus::Success => "SUCCESS",
        BuildStatus::Unstable => "UNSTABLE",
        BuildStatus::Failure => "FAILURE",
        BuildStatus::Aborted => "ABORTED",
        BuildStatus::NotBuilt => "NOT_BUILT",
        BuildStatus::Running => "BUILDING",
        BuildStatus::Disabled => "DISABLED",
        BuildStatus::Unknown => "SUCCESS",
    };
    let (message, stderr) = match index % 24 {
        0 => ("Started by user kestrel".to_string(), false),
        1 => (
            format!(
                "Obtained Jenkinsfile from git https://git.dev.internal/{job_path}.git"
            ),
            false,
        ),
        2 => ("[Pipeline] Start of Pipeline".to_string(), false),
        3 => ("[Pipeline] node".to_string(), false),
        4 => (
            "Running on build-agent-03 in /home/jenkins/workspace".to_string(),
            false,
        ),
        5 => ("[Pipeline] stage".to_string(), false),
        6 => ("[Pipeline] { (Checkout)".to_string(), false),
        7 => (
            "Checking out Revision 4f2c9a1d8e7b6c5a (main)".to_string(),
            false,
        ),
        8 => (
            " > git rev-parse --verify HEAD # timeout=10".to_string(),
            false,
        ),
        9 => ("[Pipeline] { (Build)".to_string(), false),
        10 => (
            "Compiling kestrel-api v2.14.3 (workspace)".to_string(),
            false,
        ),
        11 => (
            "   Compiling kestrel-core v0.1.0".to_string(),
            false,
        ),
        12 => (
            "warning: unused variable `retry_count` (warning emitted in backend crate)"
                .to_string(),
            true,
        ),
        13 => (
            "    Finished `release` profile [optimized] target(s) in 42.6s".to_string(),
            false,
        ),
        14 => ("[Pipeline] { (Test)".to_string(), false),
        15 => (
            format!("running {} tests", 96 + index % 32),
            false,
        ),
        16 => (
            "test result: ok. 126 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 14.2s"
                .to_string(),
            false,
        ),
        17 => ("[Pipeline] { (Package)".to_string(), false),
        18 => (
            "Archive artifacts: target/release/api, target/release/api.tar.gz".to_string(),
            false,
        ),
        19 => ("[Pipeline] }".to_string(), false),
        20 => (
            format!("Publishing image registry.dev.internal/backend/api:{build_number}"),
            false,
        ),
        21 => ("[Pipeline] End of Pipeline".to_string(), false),
        22 => (format!("Finished: {outcome}"), outcome != "SUCCESS"),
        _ => (
            format!(
                "Build #{build_number} completed with status {outcome} on {}",
                job_path.rsplit('/').next().unwrap_or(job_path)
            ),
            outcome != "SUCCESS",
        ),
    };

    LogLine {
        timestamp: Some(log_timestamp(index)),
        source: Some(format!("{job_path} #{build_number}")),
        message,
        is_stderr: stderr,
    }
}

fn log_timestamp(index: usize) -> String {
    let seconds = (10 * 3600 + 14 * 60 + 5 + index as u64) % 86_400;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    format!("2026-12-14 {hours:02}:{minutes:02}:{seconds:02}Z")
}

#[async_trait]
impl ResourceProvider for DemoJenkinsConnection {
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
                let namespace = parent_folder(&job.full_name);
                let name = last_segment(&job.full_name);
                ResourceSummary {
                    reference: ResourceRef {
                        kind: ResourceKind::Other(JOB_LABEL.to_string()),
                        namespace,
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
        let full_name = Self::full_job_name(reference);
        let state = lock_state(&self.state);
        let job = state.jobs.get(&full_name).ok_or_else(|| {
            CoreError::Provider(format!("Jenkins job `{full_name}` was not found"))
        })?;
        let yaml = serde_json::to_string_pretty(&job.summary)?;
        let describe = format!(
            "job: {}\nfull name: {}\nkind: {}\nstatus: {}\nlast build: {}\n",
            job.summary.name,
            job.summary.full_name,
            if job.summary.is_folder {
                "folder"
            } else {
                "job"
            },
            job.summary.status.label(),
            job.summary
                .last_build
                .map(|number| format!("#{number}"))
                .unwrap_or_else(|| "none".to_string())
        );
        Ok(ResourceDetail { yaml, describe })
    }

    fn log_target(&self, reference: &ResourceRef, _container: Option<&str>) -> Option<LogTarget> {
        if reference.kind != ResourceKind::Other(JOB_LABEL.to_string()) {
            return None;
        }
        let full_name = Self::full_job_name(reference);
        let state = lock_state(&self.state);
        let number = state.jobs.get(&full_name)?.summary.last_build?;
        Some(
            LogTarget::new(number.to_string())
                .with_kind(ResourceKind::Other(BUILD_LABEL.to_string()))
                .with_namespace(full_name),
        )
    }
}

/// Factory for the in-process demo Jenkins server.
pub struct DemoJenkinsFactory;

#[async_trait]
impl ProviderFactory for DemoJenkinsFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Jenkins
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(DemoJenkinsConnection {
            id: profile.id,
            read_only: profile.read_only,
            state: Arc::new(Mutex::new(DemoJenkinsState::seeded())),
        }))
    }
}

/// The Jenkins profile seeded by the demo mode.
pub fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new(
        "ci-dev",
        ServiceKind::Jenkins,
        Environment::Dev,
        "jenkins.dev.internal",
        AuthMethod::ApiToken {
            username: Some("kestrel".to_string()),
            secret_key: SecretKey::for_profile(Uuid::nil()),
        },
    );
    profile.auth = AuthMethod::ApiToken {
        username: Some("kestrel".to_string()),
        secret_key: SecretKey::for_profile(profile.id),
    };
    profile.database = Some("backend".to_string());
    profile.read_only = false;
    profile
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{CancellationToken, InMemorySecretStore, ProviderFactory};

    async fn connect(read_only: bool) -> Arc<dyn ConnectionProvider> {
        let mut profile = profile();
        profile.read_only = read_only;
        DemoJenkinsFactory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .expect("demo connect")
    }

    #[test]
    fn ci_dev_profile_is_writable() {
        let profile = profile();
        assert_eq!(profile.name, "ci-dev");
        assert_eq!(profile.environment, Environment::Dev);
        assert!(!profile.read_only);
        assert!(profile.validate().is_ok());
    }

    #[tokio::test]
    async fn folders_jobs_and_mixed_statuses_are_seeded() {
        let provider = connect(false).await;
        let cicd = provider.clone().as_cicd().expect("cicd");
        let root = cicd.list_jobs(None).await.unwrap();
        let folders: Vec<&str> = root
            .iter()
            .filter(|job| job.is_folder)
            .map(|job| job.name.as_str())
            .collect();
        assert_eq!(folders, vec!["backend", "infra"]);

        let backend = cicd.list_jobs(Some("backend")).await.unwrap();
        assert!(backend.len() >= 4);
        let statuses: Vec<BuildStatus> = backend.iter().map(|job| job.status).collect();
        for expected in [
            BuildStatus::Success,
            BuildStatus::Running,
            BuildStatus::Failure,
            BuildStatus::Unstable,
        ] {
            assert!(statuses.contains(&expected), "missing {expected:?}");
        }
    }

    #[tokio::test]
    async fn build_history_trigger_and_read_only_are_enforced() {
        let provider = connect(false).await;
        let cicd = provider.clone().as_cicd().expect("cicd");
        let builds = cicd.list_builds("backend/api", 5).await.unwrap();
        assert_eq!(builds.len(), 5);
        assert!(builds[0].number > builds[1].number);
        assert_eq!(builds[0].status, BuildStatus::Success);

        let outcome = cicd.trigger_build("backend/api").await.unwrap();
        assert!(outcome.queue_url.unwrap().starts_with("queue/item/"));
        let builds = cicd.list_builds("backend/api", 3).await.unwrap();
        assert_eq!(builds[0].number, 129);
        assert!(builds[0].building);
        assert_eq!(builds[0].status, BuildStatus::Running);

        let read_only = connect(true).await;
        let read_only_cicd = read_only.clone().as_cicd().expect("cicd");
        let err = read_only_cicd
            .trigger_build("backend/api")
            .await
            .expect_err("read-only trigger must fail");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
    }

    #[tokio::test]
    async fn resource_browser_and_log_target_use_the_job_tree() {
        let provider = connect(false).await;
        let resources = provider.clone().as_resources().expect("resources");
        assert_eq!(
            resources.root_kinds(),
            &[ResourceKind::Other("Job".to_string())]
        );
        let root = resources
            .list(&ResourceKind::Other("Job".to_string()), None)
            .await
            .unwrap();
        assert!(
            root.iter()
                .any(|job| job.reference.name == "backend"
                    && job.detail.as_deref() == Some("folder"))
        );

        let jobs = resources
            .list(&ResourceKind::Other("Job".to_string()), Some("backend"))
            .await
            .unwrap();
        let api = jobs
            .iter()
            .find(|job| job.reference.name == "api")
            .expect("api job");
        assert_eq!(api.reference.namespace.as_deref(), Some("backend"));
        let detail = resources.inspect(&api.reference).await.unwrap();
        assert!(detail.describe.contains("full name: backend/api"));

        let target = resources
            .log_target(&api.reference, None)
            .expect("log target");
        assert_eq!(target.namespace.as_deref(), Some("backend/api"));
        assert_eq!(target.name, "128");
        assert_eq!(target.kind, Some(ResourceKind::Other("Build".to_string())));
    }

    #[tokio::test]
    async fn log_stream_emits_lines_and_stops_on_cancel() {
        let provider = connect(false).await;
        let logs = provider.clone().as_logs().expect("logs");
        let target = LogTarget::new("128")
            .with_kind(ResourceKind::Other("Build".to_string()))
            .with_namespace("backend/api");
        let cancel = CancellationToken::new();
        let mut receiver = logs
            .stream_logs(LogRequest::new(target, true, None, cancel.clone()))
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("line arrives")
            .expect("channel open")
            .expect("line ok");
        assert!(first.message.contains("Started by user"));

        let second = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("second line arrives")
            .expect("channel open")
            .expect("line ok");
        assert!(second.message.contains("Jenkinsfile"));

        cancel.cancel();
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            while receiver.recv().await.is_some() {}
        })
        .await;
        assert!(closed.is_ok(), "stream must stop after cancellation");
    }

    #[tokio::test]
    async fn log_stream_rejects_non_build_targets() {
        let provider = connect(false).await;
        let logs = provider.clone().as_logs().expect("logs");
        let target = LogTarget::new("backend/api").with_kind(ResourceKind::Pod);
        let err = logs
            .stream_logs(LogRequest::new(
                target,
                true,
                None,
                CancellationToken::new(),
            ))
            .await
            .expect_err("pod targets are not Jenkins builds");
        assert!(matches!(err, CoreError::Unsupported(_)));
    }
}
