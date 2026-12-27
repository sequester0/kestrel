//! In-app update state and model.
//!
//! [`UpdateServices`] is an optional application global installed only by official release
//! builds. When it is absent the status bar shows no update pill and the model performs no update
//! work. The [`UpdateModel`] owns the non-intrusive check schedule, manual check/download/apply
//! actions and the transient state rendered by the status bar.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{App, Context, EventEmitter, Global, Window};
use kestrel_core::{
    AppliedUpdate, AvailableUpdate, DownloadProgress, InstallMode, StagedUpdate, UpdateService,
};
use tokio::sync::watch;

use crate::runtime;
use crate::theme;

/// Delay after startup before the first automatic update check.
pub const INITIAL_CHECK_DELAY: Duration = Duration::from_secs(10);
/// Recurring interval between automatic update checks.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);
/// How long the transient "Up to date" confirmation stays visible.
pub const UP_TO_DATE_DURATION: Duration = Duration::from_secs(4);
/// Deadline before showing the fallback quit message when a restart has not exited yet.
pub const APPLY_FALLBACK_DELAY: Duration = Duration::from_secs(5);

/// Shared update service installed by the application entry point.
#[derive(Clone)]
pub struct UpdateServices {
    /// Updater implementation used for checks, downloads and installs.
    pub service: Arc<dyn UpdateService>,
    /// Command-line arguments passed to the restarted process.
    pub restart_args: Vec<String>,
}

impl Global for UpdateServices {}

impl UpdateServices {
    /// Reads the installed update services, if any.
    pub fn global(cx: &App) -> Option<&Self> {
        cx.try_global::<Self>()
    }
}

/// The step that failed, so the user can retry without restarting the flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailedStep {
    /// Checking GitHub releases failed.
    Check,
    /// Downloading or verifying the update failed.
    Download(AvailableUpdate),
    /// Applying a verified staged update failed.
    Apply {
        /// Release being applied.
        update: AvailableUpdate,
        /// Verified staged artifact.
        staged: StagedUpdate,
    },
}

/// Lifecycle of the update UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    /// No update activity to show.
    Idle,
    /// A check is in flight.
    Checking {
        /// Whether the user triggered the check manually.
        manual: bool,
    },
    /// A manual check completed and no newer release is available.
    UpToDate,
    /// A newer release is available.
    Available(AvailableUpdate),
    /// A release download is in flight.
    Downloading {
        /// Release being downloaded.
        update: AvailableUpdate,
        /// Latest progress reported by the update service.
        progress: DownloadProgress,
    },
    /// The update is downloaded and verified, ready to install.
    Ready {
        /// Release that was staged.
        update: AvailableUpdate,
        /// Verified staged artifact.
        staged: StagedUpdate,
    },
    /// The staged update is being applied.
    Applying {
        /// Release being applied.
        update: AvailableUpdate,
    },
    /// Restart was requested, but the process is still alive after the fallback delay.
    AppliedPendingQuit,
    /// An update step failed.
    Failed {
        /// Step to retry when the user clicks the update pill.
        failed_step: FailedStep,
        /// Error reported by the update service.
        message: String,
        /// Whether the failed operation was user initiated.
        manual: bool,
    },
}

/// Events emitted by [`UpdateModel`] for the workspace to handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateEvent {
    /// The user asked to apply the staged update.
    RestartRequested,
}

/// Where `disable_update_checks` is read from and persisted to.
#[derive(Clone)]
enum SettingsSource {
    /// User's `ui_settings.json` on disk.
    Disk,
    /// Deterministic in-memory flag used by GPUI tests.
    #[cfg(test)]
    Memory(Arc<std::sync::atomic::AtomicBool>),
}

impl SettingsSource {
    fn disable_update_checks(&self) -> bool {
        match self {
            Self::Disk => theme::load_disable_update_checks(),
            #[cfg(test)]
            Self::Memory(disabled) => disabled.load(std::sync::atomic::Ordering::Acquire),
        }
    }

    fn persist_disable_update_checks(&self, disabled: bool, cx: &App) {
        match self {
            Self::Disk => theme::persist_disable_update_checks(disabled, cx),
            #[cfg(test)]
            Self::Memory(flag) => flag.store(disabled, std::sync::atomic::Ordering::Release),
        }
    }
}

/// GPUI model backing the status bar update menu and pill.
pub struct UpdateModel {
    services: Option<UpdateServices>,
    state: UpdateState,
    disable_update_checks: bool,
    settings: SettingsSource,
    /// Monotonic operation identifier; async completions from older operations are discarded.
    operation_seq: u64,
}

impl EventEmitter<UpdateEvent> for UpdateModel {}

impl UpdateModel {
    /// Creates the model and starts automatic checks when [`UpdateServices`] is installed.
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self::with_settings(cx, SettingsSource::Disk)
    }

    #[cfg(test)]
    fn with_memory_settings(
        cx: &mut Context<Self>,
        disabled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self::with_settings(cx, SettingsSource::Memory(disabled))
    }

    fn with_settings(cx: &mut Context<Self>, settings: SettingsSource) -> Self {
        let services = cx.try_global::<UpdateServices>().cloned();
        let disable_update_checks = settings.disable_update_checks();
        let mut this = Self {
            services,
            state: UpdateState::Idle,
            disable_update_checks,
            settings,
            operation_seq: 0,
        };
        if this.services.is_some() {
            this.start_auto_schedule(cx);
        }
        this
    }

    /// Current update lifecycle state.
    pub fn state(&self) -> &UpdateState {
        &self.state
    }

    /// Whether automatic update checks are enabled.
    pub fn auto_checks_enabled(&self) -> bool {
        !self.disable_update_checks
    }

    /// Install mode of a staged update that is ready to apply, if any.
    pub fn pending_install_mode(&self) -> Option<InstallMode> {
        match &self.state {
            UpdateState::Ready { update, .. } => Some(update.install),
            UpdateState::Failed {
                failed_step: FailedStep::Apply { update, .. },
                ..
            } => Some(update.install),
            _ => None,
        }
    }

    /// Whether the update service is installed for this app.
    pub fn has_services(&self) -> bool {
        self.services.is_some()
    }

    fn next_operation(&mut self) -> u64 {
        self.operation_seq = self.operation_seq.wrapping_add(1);
        self.operation_seq
    }

    fn start_auto_schedule(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(INITIAL_CHECK_DELAY).await;
            loop {
                let Ok(enabled) = this.update(cx, |this, cx| {
                    let disabled = this.settings.disable_update_checks();
                    if this.disable_update_checks != disabled {
                        this.disable_update_checks = disabled;
                        cx.notify();
                    }
                    !disabled
                }) else {
                    break;
                };
                if enabled {
                    let _ = this.update(cx, |this, cx| this.start_check(false, cx));
                }
                cx.background_executor().timer(CHECK_INTERVAL).await;
            }
        })
        .detach();
    }

    /// Runs a user-initiated check, ignoring the automatic-check opt-out.
    pub fn check_now(&mut self, cx: &mut Context<Self>) {
        self.start_check(true, cx);
    }

    fn start_check(&mut self, manual: bool, cx: &mut Context<Self>) {
        let Some(services) = self.services.clone() else {
            return;
        };
        if manual {
            if matches!(
                self.state,
                UpdateState::Checking { .. }
                    | UpdateState::Downloading { .. }
                    | UpdateState::Ready { .. }
                    | UpdateState::Applying { .. }
                    | UpdateState::AppliedPendingQuit
            ) {
                return;
            }
        } else if !matches!(
            self.state,
            UpdateState::Idle
                | UpdateState::Failed {
                    failed_step: FailedStep::Check,
                    ..
                }
                | UpdateState::Available(_)
        ) {
            return;
        }

        let seq = self.next_operation();
        let preserve_available = !manual && matches!(self.state, UpdateState::Available(_));
        if !preserve_available {
            self.state = UpdateState::Checking { manual };
            cx.notify();
        }

        let service = services.service.clone();
        let task = runtime::spawn_io(cx, async move { service.check().await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.operation_seq != seq {
                    return;
                }
                match result {
                    Ok(Some(update)) => {
                        this.state = UpdateState::Available(update);
                        cx.notify();
                    }
                    Ok(None) => {
                        if manual {
                            this.state = UpdateState::UpToDate;
                            this.schedule_up_to_date_clear(seq, cx);
                            cx.notify();
                        } else if !matches!(this.state, UpdateState::Available(_)) {
                            this.state = UpdateState::Idle;
                            cx.notify();
                        }
                    }
                    Err(error) => {
                        if manual {
                            this.state = UpdateState::Failed {
                                failed_step: FailedStep::Check,
                                message: error.to_string(),
                                manual: true,
                            };
                            cx.notify();
                        } else {
                            tracing::debug!(error = %error, "automatic update check failed");
                            if !matches!(this.state, UpdateState::Available(_)) {
                                this.state = UpdateState::Idle;
                                cx.notify();
                            }
                        }
                    }
                }
            });
        })
        .detach();
    }

    fn schedule_up_to_date_clear(&mut self, seq: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(UP_TO_DATE_DURATION).await;
            let _ = this.update(cx, |this, cx| {
                if this.operation_seq == seq && matches!(this.state, UpdateState::UpToDate) {
                    this.state = UpdateState::Idle;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Starts downloading the available update when the pill is clicked.
    pub fn start_download(&mut self, cx: &mut Context<Self>) {
        let update = match &self.state {
            UpdateState::Available(update) => update.clone(),
            _ => return,
        };
        self.start_download_for(update, cx);
    }

    fn start_download_for(&mut self, update: AvailableUpdate, cx: &mut Context<Self>) {
        let Some(services) = self.services.clone() else {
            return;
        };
        if update.install == InstallMode::BrowserOnly {
            return;
        }
        if matches!(
            self.state,
            UpdateState::Downloading { .. } | UpdateState::Applying { .. }
        ) {
            return;
        }

        let seq = self.next_operation();
        self.state = UpdateState::Downloading {
            update: update.clone(),
            progress: DownloadProgress::default(),
        };
        cx.notify();

        let service = services.service.clone();
        let (progress_tx, mut progress_rx) = watch::channel(DownloadProgress::default());
        let download_update = update.clone();
        let task = runtime::spawn_io(cx, async move {
            service.download(&download_update, progress_tx).await
        });

        cx.spawn(async move |this, cx| {
            loop {
                if progress_rx.changed().await.is_err() {
                    break;
                }
                let progress = *progress_rx.borrow();
                let _ = this.update(cx, |this, cx| {
                    if this.operation_seq != seq {
                        return;
                    }
                    if let UpdateState::Downloading {
                        progress: current, ..
                    } = &mut this.state
                        && *current != progress
                    {
                        *current = progress;
                        cx.notify();
                    }
                });
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.operation_seq != seq {
                    return;
                }
                match result {
                    Ok(staged) => {
                        this.state = UpdateState::Ready { update, staged };
                    }
                    Err(error) => {
                        this.state = UpdateState::Failed {
                            failed_step: FailedStep::Download(update),
                            message: error.to_string(),
                            manual: true,
                        };
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Asks the workspace to apply the staged update.
    pub fn request_restart(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.state,
            UpdateState::Ready { .. }
                | UpdateState::Failed {
                    failed_step: FailedStep::Apply { .. },
                    ..
                }
        ) {
            cx.emit(UpdateEvent::RestartRequested);
        }
    }

    /// Applies the staged update off the UI thread and restarts or quits the app.
    pub fn apply_update(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(services) = self.services.clone() else {
            return;
        };
        let (update, staged) = match &self.state {
            UpdateState::Ready { update, staged } => (update.clone(), staged.clone()),
            UpdateState::Failed {
                failed_step: FailedStep::Apply { update, staged },
                ..
            } => (update.clone(), staged.clone()),
            _ => return,
        };

        let seq = self.next_operation();
        self.state = UpdateState::Applying {
            update: update.clone(),
        };
        cx.notify();

        let service = services.service.clone();
        let restart_args = services.restart_args.clone();
        let staged_for_apply = staged.clone();
        let task = runtime::spawn_blocking_io(cx, move || service.apply(&staged_for_apply));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let restarting = this
                .update(cx, |this, cx| {
                    if this.operation_seq != seq {
                        return false;
                    }
                    match result {
                        Ok(AppliedUpdate::Restart { executable }) => {
                            cx.set_restart_path(executable);
                            cx.set_restart_arguments(
                                restart_args.into_iter().map(Into::into).collect(),
                            );
                            cx.restart();
                            true
                        }
                        Ok(AppliedUpdate::QuitForInstaller) => {
                            cx.quit();
                            false
                        }
                        Err(error) => {
                            this.state = UpdateState::Failed {
                                failed_step: FailedStep::Apply {
                                    update: update.clone(),
                                    staged: staged.clone(),
                                },
                                message: error.to_string(),
                                manual: true,
                            };
                            cx.notify();
                            false
                        }
                    }
                })
                .unwrap_or(false);
            if restarting {
                cx.background_executor().timer(APPLY_FALLBACK_DELAY).await;
                let _ = this.update(cx, |this, cx| {
                    if this.operation_seq == seq
                        && matches!(this.state, UpdateState::Applying { .. })
                    {
                        this.state = UpdateState::AppliedPendingQuit;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// Retries the exact failed step when the danger pill is clicked.
    pub fn retry_failed(&mut self, cx: &mut Context<Self>) {
        let Some(failed_step) = (match &self.state {
            UpdateState::Failed { failed_step, .. } => Some(failed_step.clone()),
            _ => None,
        }) else {
            return;
        };
        match failed_step {
            FailedStep::Check => self.start_check(true, cx),
            FailedStep::Download(update) => self.start_download_for(update, cx),
            FailedStep::Apply { update, staged } => {
                if staged.path.exists() {
                    cx.emit(UpdateEvent::RestartRequested);
                } else {
                    self.start_download_for(update, cx);
                }
            }
        }
    }

    /// Toggles automatic update checks and persists the preference.
    pub fn toggle_auto_checks(&mut self, cx: &mut Context<Self>) {
        self.disable_update_checks = !self.disable_update_checks;
        self.settings
            .persist_disable_update_checks(self.disable_update_checks, cx);
        cx.notify();
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use kestrel_core::{
        AppliedUpdate, AvailableUpdate, CoreError, CoreResult, DownloadProgress, StagedUpdate,
        UpdateService,
    };
    use tokio::sync::{Notify, watch};

    /// Configurable [`UpdateService`] for GPUI tests.
    pub(crate) struct FakeUpdateService {
        check_result: Mutex<Result<Option<AvailableUpdate>, String>>,
        check_release: Mutex<Option<std::sync::Arc<Notify>>>,
        download_result: Mutex<Result<StagedUpdate, String>>,
        apply_result: Mutex<Result<AppliedUpdate, String>>,
        check_calls: AtomicUsize,
        download_calls: AtomicUsize,
        apply_calls: AtomicUsize,
        progress_steps: Mutex<Vec<DownloadProgress>>,
        download_release: Mutex<Option<std::sync::Arc<Notify>>>,
        last_applied: Mutex<Option<StagedUpdate>>,
    }

    impl FakeUpdateService {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                check_result: Mutex::new(Ok(None)),
                check_release: Mutex::new(None),
                download_result: Mutex::new(Err("no download configured".to_string())),
                apply_result: Mutex::new(Ok(AppliedUpdate::Restart {
                    executable: std::path::PathBuf::from("/tmp/kestrel"),
                })),
                check_calls: AtomicUsize::new(0),
                download_calls: AtomicUsize::new(0),
                apply_calls: AtomicUsize::new(0),
                progress_steps: Mutex::new(Vec::new()),
                download_release: Mutex::new(None),
                last_applied: Mutex::new(None),
            })
        }

        pub(crate) fn set_check_result(&self, result: Result<Option<AvailableUpdate>, String>) {
            *self
                .check_result
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = result;
        }

        pub(crate) fn set_check_release(&self, release: Option<std::sync::Arc<Notify>>) {
            *self
                .check_release
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = release;
        }

        pub(crate) fn set_download_result(&self, result: Result<StagedUpdate, String>) {
            *self
                .download_result
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = result;
        }

        pub(crate) fn set_apply_result(&self, result: Result<AppliedUpdate, String>) {
            *self
                .apply_result
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = result;
        }

        pub(crate) fn set_progress_steps(&self, steps: Vec<DownloadProgress>) {
            *self
                .progress_steps
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = steps;
        }

        pub(crate) fn set_download_release(&self, release: Option<std::sync::Arc<Notify>>) {
            *self
                .download_release
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = release;
        }

        pub(crate) fn check_calls(&self) -> usize {
            self.check_calls.load(Ordering::SeqCst)
        }

        pub(crate) fn download_calls(&self) -> usize {
            self.download_calls.load(Ordering::SeqCst)
        }

        pub(crate) fn apply_calls(&self) -> usize {
            self.apply_calls.load(Ordering::SeqCst)
        }

        pub(crate) fn last_applied(&self) -> Option<StagedUpdate> {
            self.last_applied
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    #[async_trait]
    impl UpdateService for FakeUpdateService {
        async fn check(&self) -> CoreResult<Option<AvailableUpdate>> {
            self.check_calls.fetch_add(1, Ordering::SeqCst);
            let release = self
                .check_release
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(release) = release {
                release.notified().await;
            }
            self.check_result
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
                .map_err(CoreError::Provider)
        }

        async fn download(
            &self,
            _update: &AvailableUpdate,
            progress: watch::Sender<DownloadProgress>,
        ) -> CoreResult<StagedUpdate> {
            self.download_calls.fetch_add(1, Ordering::SeqCst);
            let steps = self
                .progress_steps
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            for step in steps {
                let _ = progress.send_replace(step);
            }
            let release = self
                .download_release
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(release) = release {
                release.notified().await;
            }
            self.download_result
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
                .map_err(CoreError::Provider)
        }

        fn apply(&self, staged: &StagedUpdate) -> CoreResult<AppliedUpdate> {
            self.apply_calls.fetch_add(1, Ordering::SeqCst);
            *self
                .last_applied
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(staged.clone());
            self.apply_result
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
                .map_err(CoreError::Provider)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use gpui_kit::component::Root;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext};
    use kestrel_core::{
        AppliedUpdate, AvailableUpdate, DownloadProgress, InMemoryProfileStore,
        InMemorySecretStore, InstallMode, ProfileService, ProviderRegistry, SecretStore,
    };
    use tokio::sync::Notify;

    use super::test_support::FakeUpdateService;
    use super::*;
    use crate::runtime::TokioRuntime;
    use crate::state::{AppServices, ProfilesModel};
    use crate::status_bar::StatusBarView;

    fn install_base_services(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
            let store = Arc::new(InMemoryProfileStore::new());
            let profiles = Arc::new(ProfileService::new(store, secrets.clone()));
            cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
            cx.set_global(AppServices {
                profiles,
                secrets,
                providers: Arc::new(ProviderRegistry::new()),
                ai: Arc::new(crate::test_support::TestAiAssistant::new()),
                startup_warning: None,
            });
        });
        cx.executor().allow_parking();
    }

    fn build_harness(
        cx: &mut TestAppContext,
        services: Option<UpdateServices>,
        disable_update_checks: Option<Arc<AtomicBool>>,
    ) -> (Entity<UpdateModel>, &mut VisualTestContext) {
        install_base_services(cx);
        if let Some(services) = services {
            cx.update(|cx| cx.set_global(services));
        }
        let model_slot: Rc<RefCell<Option<Entity<UpdateModel>>>> = Rc::default();
        let capture = model_slot.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profiles = cx.new(|_| ProfilesModel::default());
            let model = match disable_update_checks {
                Some(disabled) => cx.new(|cx| UpdateModel::with_memory_settings(cx, disabled)),
                None => cx.new(UpdateModel::new),
            };
            *capture.borrow_mut() = Some(model.clone());
            let status_bar = cx.new(|cx| StatusBarView::new(profiles, model, cx));
            Root::new(status_bar, window, cx)
        });
        let model = model_slot
            .borrow_mut()
            .take()
            .expect("the window builds the update model");
        (model, vcx)
    }

    fn update(install: InstallMode) -> AvailableUpdate {
        AvailableUpdate {
            version: "0.2.0".to_string(),
            release_url: "https://github.com/sequester0/kestrel/releases/tag/v0.2.0".to_string(),
            install,
        }
    }

    fn staged(install: InstallMode) -> StagedUpdate {
        StagedUpdate {
            version: "0.2.0".to_string(),
            path: PathBuf::from("/tmp/opencode/Kestrel-0.2.0"),
            install,
        }
    }

    fn services(fake: &Arc<FakeUpdateService>, restart_args: Vec<String>) -> UpdateServices {
        UpdateServices {
            service: fake.clone(),
            restart_args,
        }
    }

    fn render(vcx: &mut VisualTestContext) {
        vcx.run_until_parked();
        for _ in 0..3 {
            vcx.update(|window, cx| window.render_frame(cx));
            vcx.run_until_parked();
        }
    }

    fn has_label(vcx: &mut VisualTestContext, expected: &str) -> bool {
        vcx.update(|window, _| window.try_find_by_label(expected).is_some())
    }

    fn settle(vcx: &mut VisualTestContext, mut ready: impl FnMut(&mut VisualTestContext) -> bool) {
        for _ in 0..600 {
            vcx.run_until_parked();
            if ready(vcx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        vcx.run_until_parked();
        assert!(ready(vcx), "timed out waiting for an update condition");
    }

    fn click(vcx: &mut VisualTestContext, id: &'static str) {
        vcx.update(|window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        });
        vcx.run_until_parked();
    }

    fn state(model: &Entity<UpdateModel>, vcx: &mut VisualTestContext) -> UpdateState {
        model.read_with(vcx, |model, _| model.state().clone())
    }

    #[gpui_kit::test]
    fn update_pill_renders_available_downloading_and_ready_states(cx: &mut TestAppContext) {
        let fake = FakeUpdateService::new();
        fake.set_check_result(Ok(Some(update(InstallMode::RestartInPlace))));
        fake.set_progress_steps(vec![DownloadProgress {
            received: 42,
            total: Some(100),
        }]);
        let release = Arc::new(Notify::new());
        fake.set_download_release(Some(release.clone()));
        fake.set_download_result(Ok(staged(InstallMode::RestartInPlace)));

        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, Vec::new())),
            Some(Arc::new(AtomicBool::new(false))),
        );
        render(vcx);
        assert!(!has_label(vcx, "Update v0.2.0"));

        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Available(_))
        });
        render(vcx);
        assert!(has_label(vcx, "Update v0.2.0"));

        click(vcx, "update-pill");
        settle(vcx, |vcx| {
            matches!(
                state(&model, vcx),
                UpdateState::Downloading { progress, .. } if progress.received == 42
            )
        });
        render(vcx);
        assert!(has_label(vcx, "42%"));

        release.notify_one();
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Ready { .. })
        });
        render(vcx);
        assert!(has_label(vcx, "Restart to Update"));
    }

    #[gpui_kit::test]
    fn downloading_without_total_shows_indeterminate_label(cx: &mut TestAppContext) {
        let fake = FakeUpdateService::new();
        fake.set_check_result(Ok(Some(update(InstallMode::RestartInPlace))));
        fake.set_progress_steps(vec![DownloadProgress {
            received: 10,
            total: None,
        }]);
        let release = Arc::new(Notify::new());
        fake.set_download_release(Some(release.clone()));
        fake.set_download_result(Ok(staged(InstallMode::RestartInPlace)));
        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, Vec::new())),
            Some(Arc::new(AtomicBool::new(false))),
        );

        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Available(_))
        });
        click(vcx, "update-pill");
        settle(vcx, |vcx| {
            matches!(
                state(&model, vcx),
                UpdateState::Downloading { progress, .. } if progress.received == 10
            )
        });
        render(vcx);
        assert!(has_label(vcx, "Downloading…"));
        release.notify_one();
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Ready { .. })
        });
    }

    #[gpui_kit::test]
    fn open_installer_ready_pill_says_open_installer(cx: &mut TestAppContext) {
        let fake = FakeUpdateService::new();
        fake.set_check_result(Ok(Some(update(InstallMode::OpenInstaller))));
        fake.set_download_result(Ok(staged(InstallMode::OpenInstaller)));
        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, Vec::new())),
            Some(Arc::new(AtomicBool::new(false))),
        );

        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Available(_))
        });
        click(vcx, "update-pill");
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Ready { .. })
        });
        render(vcx);
        assert!(has_label(vcx, "Open Installer"));
        assert!(!has_label(vcx, "Restart to Update"));
    }

    #[gpui_kit::test]
    fn failed_pill_shows_message_and_retries_the_failed_step(cx: &mut TestAppContext) {
        let fake = FakeUpdateService::new();
        fake.set_check_result(Err("network offline".to_string()));
        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, Vec::new())),
            Some(Arc::new(AtomicBool::new(false))),
        );

        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        settle(vcx, |vcx| {
            matches!(
                state(&model, vcx),
                UpdateState::Failed {
                    failed_step: FailedStep::Check,
                    ..
                }
            )
        });
        render(vcx);
        assert!(has_label(vcx, "Update failed"));
        let description = vcx.update(|window, _| {
            window
                .find_by_label("Update failed")
                .description()
                .map(str::to_string)
        });
        assert!(
            description
                .as_deref()
                .is_some_and(|text| text.contains("network offline"))
        );

        fake.set_check_result(Ok(Some(update(InstallMode::RestartInPlace))));
        click(vcx, "update-pill");
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Available(_))
        });
        assert_eq!(fake.check_calls(), 2);

        fake.set_download_result(Err("checksum mismatch".to_string()));
        vcx.update(|_, cx| {
            model.update(cx, |model, cx| model.start_download(cx));
        });
        settle(vcx, |vcx| {
            matches!(
                state(&model, vcx),
                UpdateState::Failed {
                    failed_step: FailedStep::Download(_),
                    ..
                }
            )
        });
        render(vcx);
        assert!(has_label(vcx, "Update failed"));

        fake.set_download_result(Ok(staged(InstallMode::RestartInPlace)));
        click(vcx, "update-pill");
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Ready { .. })
        });
        assert_eq!(fake.download_calls(), 2);
    }

    #[gpui_kit::test]
    fn manual_up_to_date_pill_clears_after_a_short_delay(cx: &mut TestAppContext) {
        let fake = FakeUpdateService::new();
        fake.set_check_result(Ok(None));
        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, Vec::new())),
            Some(Arc::new(AtomicBool::new(false))),
        );

        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::UpToDate)
        });
        render(vcx);
        assert!(has_label(vcx, "Up to date"));

        vcx.executor()
            .advance_clock(UP_TO_DATE_DURATION + Duration::from_millis(100));
        settle(vcx, |vcx| matches!(state(&model, vcx), UpdateState::Idle));
        render(vcx);
        assert!(!has_label(vcx, "Up to date"));
    }

    #[gpui_kit::test]
    fn absent_update_services_hides_pill_and_performs_no_work(cx: &mut TestAppContext) {
        let fake = FakeUpdateService::new();
        let (model, vcx) = build_harness(cx, None, Some(Arc::new(AtomicBool::new(false))));
        render(vcx);
        assert!(vcx.debug_bounds("update-pill").is_none());
        assert!(!model.read_with(vcx, |model, _| model.has_services()));
        click(vcx, "status-version-menu");
        render(vcx);
        assert!(
            vcx.update(|window, _| { window.try_find_by_label("Check for Updates").is_none() })
        );
        assert!(
            vcx.update(|window, _| { window.try_find_by_label("Check Automatically").is_none() })
        );
        assert!(vcx.update(|window, _| { window.try_find_by_label("Release Notes").is_some() }));
        click(vcx, "status-version-menu");

        vcx.update(|_, cx| {
            model.update(cx, |model, cx| {
                model.check_now(cx);
                model.start_download(cx);
                model.retry_failed(cx);
            });
        });
        vcx.executor()
            .advance_clock(INITIAL_CHECK_DELAY + Duration::from_millis(100));
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(25));
        vcx.run_until_parked();
        assert!(matches!(state(&model, vcx), UpdateState::Idle));
        assert_eq!(fake.check_calls(), 0);
        assert_eq!(fake.download_calls(), 0);
        assert_eq!(fake.apply_calls(), 0);
        render(vcx);
        assert!(vcx.debug_bounds("update-pill").is_none());
    }

    #[gpui_kit::test]
    fn disable_update_checks_stops_automatic_checks_but_allows_manual_checks(
        cx: &mut TestAppContext,
    ) {
        let fake = FakeUpdateService::new();
        fake.set_check_result(Ok(None));
        let disabled = Arc::new(AtomicBool::new(true));
        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, Vec::new())),
            Some(disabled.clone()),
        );

        vcx.executor()
            .advance_clock(INITIAL_CHECK_DELAY + Duration::from_millis(100));
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(25));
        vcx.run_until_parked();
        assert_eq!(fake.check_calls(), 0, "disabled auto checks must not run");
        assert!(matches!(state(&model, vcx), UpdateState::Idle));

        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::UpToDate)
        });
        assert_eq!(fake.check_calls(), 1);

        vcx.update(|_, cx| {
            model.update(cx, |model, cx| model.toggle_auto_checks(cx));
        });
        assert!(!disabled.load(Ordering::SeqCst));
        assert!(model.read_with(vcx, |model, _| model.auto_checks_enabled()));
        vcx.update(|_, cx| {
            model.update(cx, |model, cx| model.toggle_auto_checks(cx));
        });
        assert!(disabled.load(Ordering::SeqCst));
        assert!(!model.read_with(vcx, |model, _| model.auto_checks_enabled()));
    }

    #[gpui_kit::test]
    fn automatic_checks_run_at_startup_and_every_four_hours_and_reread_settings(
        cx: &mut TestAppContext,
    ) {
        let fake = FakeUpdateService::new();
        fake.set_check_result(Ok(None));
        let disabled = Arc::new(AtomicBool::new(false));
        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, Vec::new())),
            Some(disabled.clone()),
        );

        vcx.executor()
            .advance_clock(INITIAL_CHECK_DELAY + Duration::from_millis(100));
        settle(vcx, |vcx| {
            fake.check_calls() == 1 && matches!(state(&model, vcx), UpdateState::Idle)
        });

        vcx.executor()
            .advance_clock(CHECK_INTERVAL + Duration::from_millis(100));
        settle(vcx, |vcx| {
            fake.check_calls() == 2 && matches!(state(&model, vcx), UpdateState::Idle)
        });

        // A setting change made outside the UI must be observed before the next automatic check.
        disabled.store(true, Ordering::SeqCst);
        vcx.executor()
            .advance_clock(CHECK_INTERVAL + Duration::from_millis(100));
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(25));
        vcx.run_until_parked();
        assert_eq!(fake.check_calls(), 2);

        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        settle(vcx, |vcx| {
            fake.check_calls() == 3 && matches!(state(&model, vcx), UpdateState::UpToDate)
        });
    }

    #[gpui_kit::test]
    fn version_menu_offers_check_auto_toggle_and_release_notes(cx: &mut TestAppContext) {
        let fake = FakeUpdateService::new();
        fake.set_check_result(Ok(None));
        let disabled = Arc::new(AtomicBool::new(false));
        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, Vec::new())),
            Some(disabled.clone()),
        );
        render(vcx);

        click(vcx, "status-version-menu");
        render(vcx);
        assert!(
            vcx.update(|window, _| { window.try_find_by_label("Check for Updates").is_some() })
        );
        assert!(
            vcx.update(|window, _| { window.try_find_by_label("Check Automatically").is_some() })
        );
        assert!(vcx.update(|window, _| { window.try_find_by_label("Release Notes").is_some() }));

        let check_bounds =
            vcx.update(|window, _| window.find_by_label("Check for Updates").bounds());
        vcx.simulate_click(check_bounds.center(), gpui_kit::Modifiers::default());
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::UpToDate)
        });
        assert_eq!(fake.check_calls(), 1);
        render(vcx);

        click(vcx, "status-version-menu");
        render(vcx);
        let toggle_bounds =
            vcx.update(|window, _| window.find_by_label("Check Automatically").bounds());
        vcx.simulate_click(toggle_bounds.center(), gpui_kit::Modifiers::default());
        vcx.run_until_parked();
        assert!(disabled.load(Ordering::SeqCst));
        assert!(!model.read_with(vcx, |model, _| model.auto_checks_enabled()));
        render(vcx);

        click(vcx, "status-version-menu");
        render(vcx);
        let notes_bounds = vcx.update(|window, _| window.find_by_label("Release Notes").bounds());
        vcx.simulate_click(notes_bounds.center(), gpui_kit::Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            vcx.opened_url().as_deref(),
            Some(concat!(
                "https://github.com/sequester0/kestrel/releases/tag/v",
                env!("CARGO_PKG_VERSION")
            ))
        );
    }

    #[gpui_kit::test]
    fn browser_only_update_opens_the_release_url(cx: &mut TestAppContext) {
        let fake = FakeUpdateService::new();
        let available = AvailableUpdate {
            version: "0.3.0".to_string(),
            release_url: "https://example.test/releases/v0.3.0".to_string(),
            install: InstallMode::BrowserOnly,
        };
        fake.set_check_result(Ok(Some(available)));
        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, Vec::new())),
            Some(Arc::new(AtomicBool::new(false))),
        );

        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Available(_))
        });
        render(vcx);
        assert!(has_label(vcx, "Get v0.3.0"));

        click(vcx, "update-pill");
        assert_eq!(
            vcx.opened_url().as_deref(),
            Some("https://example.test/releases/v0.3.0")
        );
        assert_eq!(fake.download_calls(), 0);
    }

    #[gpui_kit::test]
    fn restart_in_place_apply_passes_exact_executable_and_arguments(cx: &mut TestAppContext) {
        let fake = FakeUpdateService::new();
        let available = update(InstallMode::RestartInPlace);
        let staged_update = staged(InstallMode::RestartInPlace);
        let executable = PathBuf::from("/opt/kestrel/bin/kestrel");
        fake.set_check_result(Ok(Some(available)));
        fake.set_download_result(Ok(staged_update.clone()));
        fake.set_apply_result(Ok(AppliedUpdate::Restart {
            executable: executable.clone(),
        }));
        let restart_args = vec!["--profile".to_string(), "work".to_string()];
        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, restart_args.clone())),
            Some(Arc::new(AtomicBool::new(false))),
        );

        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Available(_))
        });
        vcx.update(|_, cx| {
            model.update(cx, |model, cx| model.start_download(cx));
        });
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Ready { .. })
        });

        let mut restart = vcx.cx.expect_restart();
        vcx.update(|window, cx| {
            model.update(cx, |model, cx| model.apply_update(window, cx));
        });
        let mut captured = None;
        for _ in 0..600 {
            vcx.run_until_parked();
            match restart.try_recv() {
                Ok(Some(value)) => {
                    captured = Some(value);
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(error) => panic!("restart channel closed: {error}"),
            }
        }
        let (path, args) = captured.expect("apply must request a restart");
        assert_eq!(path, Some(executable));
        assert_eq!(
            args,
            vec![OsString::from("--profile"), OsString::from("work")]
        );
        assert_eq!(fake.last_applied(), Some(staged_update));

        render(vcx);
        assert!(has_label(vcx, "Updating…"));
        vcx.executor()
            .advance_clock(APPLY_FALLBACK_DELAY + Duration::from_millis(100));
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::AppliedPendingQuit)
        });
        render(vcx);
        assert!(has_label(vcx, "Restart Kestrel to finish update"));

        let check_calls = fake.check_calls();
        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        vcx.run_until_parked();
        assert_eq!(fake.check_calls(), check_calls);
        assert!(matches!(
            state(&model, vcx),
            UpdateState::AppliedPendingQuit
        ));
    }

    #[gpui_kit::test]
    fn automatic_check_preserves_available_pill_and_advances_to_newer_release(
        cx: &mut TestAppContext,
    ) {
        let fake = FakeUpdateService::new();
        let available = update(InstallMode::RestartInPlace);
        fake.set_check_result(Ok(Some(available.clone())));
        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, Vec::new())),
            Some(Arc::new(AtomicBool::new(false))),
        );

        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        settle(vcx, |vcx| {
            state(&model, vcx) == UpdateState::Available(available.clone())
        });

        let release = Arc::new(Notify::new());
        fake.set_check_release(Some(release.clone()));
        fake.set_check_result(Err("network offline".to_string()));
        vcx.update(|_, cx| model.update(cx, |model, cx| model.start_check(false, cx)));
        settle(vcx, |_| fake.check_calls() == 2);
        assert_eq!(
            state(&model, vcx),
            UpdateState::Available(available.clone()),
            "an automatic check must not replace the available pill with Checking"
        );
        release.notify_one();
        settle(vcx, |vcx| {
            state(&model, vcx) == UpdateState::Available(available.clone())
        });
        fake.set_check_release(None);

        fake.set_check_result(Ok(None));
        vcx.update(|_, cx| model.update(cx, |model, cx| model.start_check(false, cx)));
        settle(vcx, |vcx| {
            fake.check_calls() == 3
                && state(&model, vcx) == UpdateState::Available(available.clone())
        });

        let newer = AvailableUpdate {
            version: "0.3.0".to_string(),
            release_url: "https://github.com/sequester0/kestrel/releases/tag/v0.3.0".to_string(),
            install: InstallMode::RestartInPlace,
        };
        fake.set_check_result(Ok(Some(newer.clone())));
        vcx.update(|_, cx| model.update(cx, |model, cx| model.start_check(false, cx)));
        settle(vcx, |vcx| {
            fake.check_calls() == 4 && state(&model, vcx) == UpdateState::Available(newer.clone())
        });
    }

    #[gpui_kit::test]
    fn automatic_check_recovers_from_failed_check(cx: &mut TestAppContext) {
        let fake = FakeUpdateService::new();
        fake.set_check_result(Err("network offline".to_string()));
        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, Vec::new())),
            Some(Arc::new(AtomicBool::new(false))),
        );

        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        settle(vcx, |vcx| {
            matches!(
                state(&model, vcx),
                UpdateState::Failed {
                    failed_step: FailedStep::Check,
                    ..
                }
            )
        });

        let available = update(InstallMode::RestartInPlace);
        fake.set_check_result(Ok(Some(available.clone())));
        vcx.update(|_, cx| model.update(cx, |model, cx| model.start_check(false, cx)));
        settle(vcx, |vcx| {
            fake.check_calls() == 2
                && state(&model, vcx) == UpdateState::Available(available.clone())
        });
    }

    #[gpui_kit::test]
    fn retrying_failed_apply_redownloads_when_staged_file_is_missing(cx: &mut TestAppContext) {
        let fake = FakeUpdateService::new();
        let available = update(InstallMode::RestartInPlace);
        let missing_staged = StagedUpdate {
            version: "0.2.0".to_string(),
            path: std::env::temp_dir().join(format!(
                "kestrel-missing-staged-{}-{}",
                std::process::id(),
                line!()
            )),
            install: InstallMode::RestartInPlace,
        };
        assert!(!missing_staged.path.exists());
        fake.set_check_result(Ok(Some(available.clone())));
        fake.set_download_result(Ok(missing_staged.clone()));
        fake.set_apply_result(Err("could not replace executable".to_string()));
        let (model, vcx) = build_harness(
            cx,
            Some(services(&fake, Vec::new())),
            Some(Arc::new(AtomicBool::new(false))),
        );

        vcx.update(|_, cx| model.update(cx, |model, cx| model.check_now(cx)));
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Available(_))
        });
        vcx.update(|_, cx| {
            model.update(cx, |model, cx| model.start_download(cx));
        });
        settle(vcx, |vcx| {
            matches!(state(&model, vcx), UpdateState::Ready { .. })
        });
        vcx.update(|window, cx| {
            model.update(cx, |model, cx| model.apply_update(window, cx));
        });
        settle(vcx, |vcx| {
            matches!(
                state(&model, vcx),
                UpdateState::Failed {
                    failed_step: FailedStep::Apply { .. },
                    ..
                }
            )
        });
        assert_eq!(fake.apply_calls(), 1);

        let redownloaded = staged(InstallMode::RestartInPlace);
        fake.set_download_result(Ok(redownloaded.clone()));
        vcx.update(|_, cx| model.update(cx, |model, cx| model.retry_failed(cx)));
        settle(vcx, |vcx| {
            state(&model, vcx)
                == UpdateState::Ready {
                    update: available.clone(),
                    staged: redownloaded.clone(),
                }
        });
        assert_eq!(fake.download_calls(), 2);
        assert_eq!(fake.apply_calls(), 1);
    }
}
