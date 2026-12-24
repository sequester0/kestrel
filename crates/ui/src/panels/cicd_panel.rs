//! Jenkins job browser: folders, build history, triggering and build logs.
//!
//! The panel borrows the [`CiCdProvider`] capability of the shared session. Selecting a job lists
//! its recent builds; asking for a build's console emits [`CiCdPanelEvent::OpenLogs`], which the
//! workspace routes to the existing [`crate::panels::LogPanel`] so build output streams through
//! the same reader and filter as pod logs.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel as DockPanel, PanelEvent};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    AgentFocus, BuildStatus, BuildSummary, ConnectionProfile, Environment, JobSummary, LogTarget,
    ResourceKind, ServiceKind, StatusLevel,
};
use uuid::Uuid;

use crate::connection_color;
use crate::connections::{ConnectionEvent, ConnectionManager, ConnectionStatus};
use crate::icons::{Lucide, service_brand_icon};
use crate::panels::format_util::human_duration;
use crate::runtime;
use crate::session::SavedTab;
use crate::state::{ProfilesModel, StatusMessage};

/// Height of the compact single-row toolbar.
const TOOLBAR_HEIGHT: Pixels = px(40.);

/// Height of one virtualized job row.
const ROW_HEIGHT: Pixels = px(26.);

/// Number of builds requested per job.
const BUILD_LIMIT: usize = 20;

/// Events raised by [`CiCdPanel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiCdPanelEvent {
    /// The panel left the dock; the tab for this connection can be forgotten.
    Closed(Uuid),
    /// The user asked the AI Copilot to investigate the selected build.
    OpenCopilot {
        /// Build context to pass to the Copilot.
        focus: AgentFocus,
        /// Prefilled or immediately launched prompt.
        prompt: String,
    },
    /// The user asked for one build's console output.
    OpenLogs {
        /// Connection the build belongs to.
        connection_id: Uuid,
        /// Build log target understood by the Jenkins provider.
        target: LogTarget,
        /// Title shown in the dock tab.
        title: String,
    },
    /// The persisted state of the panel changed and should be saved.
    SessionChanged,
}

/// A dockable Jenkins browser bound to one connection profile.
pub struct CiCdPanel {
    profile: ConnectionProfile,
    read_only: bool,
    missing: bool,
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    focus_handle: FocusHandle,

    folder: String,
    jobs: Vec<JobSummary>,
    loading: bool,

    selected: Option<String>,
    selected_status: Option<BuildStatus>,
    /// Job to select once the listing that contains it has loaded.
    pending_focus: Option<String>,
    builds: Vec<BuildSummary>,
    builds_loading: bool,
    triggering: bool,

    status: Option<StatusMessage>,
    generation: u64,
    builds_generation: u64,
    scroll: UniformListScrollHandle,
    list_task: Option<Task<()>>,
    builds_task: Option<Task<()>>,
    trigger_task: Option<Task<()>>,
    needs_connect: bool,
    _subscriptions: Vec<Subscription>,
}

impl CiCdPanel {
    /// Builds the panel state and leases the connection without touching the network.
    fn build(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let folder = profile
            .database
            .clone()
            .map(|folder| normalize_folder(&folder))
            .unwrap_or_default();

        let mut this = Self {
            read_only: profile.read_only,
            profile,
            missing: false,
            profiles,
            connections: connections.clone(),
            focus_handle: cx.focus_handle(),
            folder,
            jobs: Vec::new(),
            loading: false,
            selected: None,
            selected_status: None,
            pending_focus: None,
            builds: Vec::new(),
            builds_loading: false,
            triggering: false,
            status: None,
            generation: 0,
            builds_generation: 0,
            scroll: UniformListScrollHandle::new(),
            list_task: None,
            builds_task: None,
            trigger_task: None,
            needs_connect: false,
            _subscriptions: Vec::new(),
        };
        this.subscribe(window, cx);
        let id = this.profile.id;
        connections.update(cx, |manager, _| manager.add_lease(id));
        this
    }

    /// Opens the shared session and loads the job list.
    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.profile.id;
        self.connections
            .update(cx, |manager, cx| manager.ensure_connected(id, cx));
        self.load_jobs(window, cx);
    }

    /// Builds the panel and leases the connection from `connections`.
    pub fn new(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(profile, profiles, connections, window, cx);
        this.connect(window, cx);
        this
    }

    /// Builds a lazily restorable panel; the first activation connects it.
    pub fn restored(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        folder: String,
        job: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(profile, profiles, connections, window, cx);
        this.folder = normalize_folder(&folder);
        this.pending_focus = job;
        this.needs_connect = true;
        this
    }

    /// Persisted session description of this panel.
    pub fn saved_tab(&self, _cx: &App) -> SavedTab {
        SavedTab::CiCd {
            connection_id: self.profile.id,
            folder: self.folder.clone(),
            job: self.selected.clone().or_else(|| self.pending_focus.clone()),
        }
    }

    /// The profile this panel is bound to.
    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    /// Focus context for the AI Copilot.
    pub fn agent_focus(&self) -> AgentFocus {
        AgentFocus::Build {
            connection: self.profile.id,
            job: self.selected.clone().or_else(|| self.pending_focus.clone()),
            number: self.builds.first().map(|build| build.number),
        }
    }

    fn newest_failed_build_number(&self) -> Option<u64> {
        self.builds
            .iter()
            .find(|build| build.status == BuildStatus::Failure)
            .map(|build| build.number)
    }

    /// Replaces the snapshot shown by the panel after an edit.
    pub fn set_profile(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        self.read_only = profile.read_only;
        self.profile = profile;
        self.missing = false;
        cx.notify();
    }

    /// Marks the panel as pointing at a profile that no longer exists.
    pub fn mark_missing(&mut self, cx: &mut Context<Self>) {
        self.missing = true;
        self.stop_tasks();
        self.jobs.clear();
        self.builds.clear();
        self.selected = None;
        self.pending_focus = None;
        self.status = None;
        cx.notify();
    }

    /// Selects `job_path` and navigates to its folder.
    ///
    /// The explorer cannot tell a job from a folder, so the target is classified by the listing
    /// it belongs to: a folder is entered, a job is selected and its builds are loaded.
    pub fn focus_job(&mut self, job_path: String, window: &mut Window, cx: &mut Context<Self>) {
        let job_path = normalize_folder(&job_path);
        self.folder = parent_folder(&job_path);
        self.pending_focus = Some(job_path);
        self.selected = None;
        self.selected_status = None;
        self.builds.clear();
        self.load_jobs(window, cx);
        cx.emit(CiCdPanelEvent::SessionChanged);
    }

    fn subscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let connections = self.connections.clone();
        self._subscriptions.push(cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ConnectionEvent, window, cx| {
                let ConnectionEvent::StateChanged(id) = event else {
                    return;
                };
                if *id != this.profile.id {
                    return;
                }
                match this.connections.read(cx).status(*id) {
                    ConnectionStatus::Ready => this.load_jobs(window, cx),
                    ConnectionStatus::Failed(message) => {
                        this.loading = false;
                        this.set_error(message.clone(), cx);
                    }
                    ConnectionStatus::Idle | ConnectionStatus::Connecting => {}
                }
                cx.notify();
            },
        ));
    }

    /// Lists the jobs and folders of the current folder.
    fn load_jobs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.missing {
            return;
        }
        let Some(provider) = self.connections.read(cx).cicd(self.profile.id) else {
            self.connections.update(cx, |manager, cx| {
                manager.ensure_connected(self.profile.id, cx)
            });
            return;
        };

        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let folder = self.folder.clone();
        self.jobs.clear();
        self.loading = true;
        self.status = None;
        cx.notify();

        let task = runtime::spawn_io(cx, async move {
            let folder = (!folder.is_empty()).then_some(folder.as_str());
            provider.list_jobs(folder).await
        });
        self.list_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(mut jobs) => {
                        jobs.sort_by(|left, right| {
                            right
                                .is_folder
                                .cmp(&left.is_folder)
                                .then_with(|| left.name.cmp(&right.name))
                        });
                        this.jobs = jobs;
                        if let Some(selected) = &this.selected {
                            this.selected_status = this
                                .jobs
                                .iter()
                                .find(|job| &job.full_name == selected)
                                .map(|job| job.status);
                        }
                        if let Some(pending) = this.pending_focus.take() {
                            match this
                                .jobs
                                .iter()
                                .find(|job| job.full_name == pending)
                                .cloned()
                            {
                                Some(job) if job.is_folder => {
                                    this.folder = job.full_name.clone();
                                    this.load_jobs(window, cx);
                                }
                                Some(job) => {
                                    this.selected = Some(job.full_name.clone());
                                    this.selected_status = Some(job.status);
                                    this.load_builds(job.full_name.clone(), window, cx);
                                }
                                None => {
                                    // Deeper folders are loaded lazily; still show the builds the
                                    // provider reports for the full path.
                                    this.selected = Some(pending.clone());
                                    this.builds.clear();
                                    this.load_builds(pending, window, cx);
                                }
                            }
                        }
                    }
                    Err(err) => this.set_error(format!("Could not list jobs: {err}"), cx),
                }
                cx.notify();
            });
        }));
    }

    /// Lists the recent builds of `job_path`.
    fn load_builds(&mut self, job_path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider) = self.connections.read(cx).cicd(self.profile.id) else {
            return;
        };

        self.builds_generation = self.builds_generation.wrapping_add(1);
        let generation = self.builds_generation;
        self.builds_loading = true;
        cx.notify();

        let task = runtime::spawn_io(cx, async move {
            provider.list_builds(&job_path, BUILD_LIMIT).await
        });
        self.builds_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.builds_generation != generation {
                    return;
                }
                this.builds_loading = false;
                match result {
                    Ok(builds) => this.builds = builds,
                    Err(err) => this.set_error(format!("Could not list builds: {err}"), cx),
                }
                cx.emit(CiCdPanelEvent::SessionChanged);
                cx.notify();
            });
        }));
    }

    fn navigate(&mut self, folder: String, window: &mut Window, cx: &mut Context<Self>) {
        self.folder = normalize_folder(&folder);
        self.pending_focus = None;
        self.selected = None;
        self.selected_status = None;
        self.builds.clear();
        self.load_jobs(window, cx);
        cx.emit(CiCdPanelEvent::SessionChanged);
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let folder = parent_folder(&self.folder);
        self.navigate(folder, window, cx);
    }

    fn select_job(&mut self, job: &JobSummary, window: &mut Window, cx: &mut Context<Self>) {
        if job.is_folder {
            self.navigate(job.full_name.clone(), window, cx);
            return;
        }
        self.pending_focus = None;
        self.selected = Some(job.full_name.clone());
        self.selected_status = Some(job.status);
        self.builds.clear();
        self.load_builds(job.full_name.clone(), window, cx);
        cx.notify();
        cx.emit(CiCdPanelEvent::SessionChanged);
    }

    /// Triggers a build, asking for confirmation on production pipelines.
    fn trigger(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(job) = self.selected.clone() else {
            return;
        };
        if self.profile.environment != Environment::Prod {
            self.trigger_now(window, cx);
            return;
        }

        let entity = cx.entity();
        let job_name = short_job(&job).to_string();
        window.open_alert_dialog(cx, move |alert, _window, _cx| {
            let entity = entity.clone();
            let job_name = job_name.clone();
            alert
                .confirm()
                .title("Trigger production build")
                .description(format!(
                    "`{job_name}` belongs to a production pipeline. Triggering it deploys the \
                     configured pipeline."
                ))
                .ok_text("Trigger")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    entity.update(cx, |this, cx| this.trigger_now(window, cx));
                    true
                })
        });
    }

    fn trigger_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(job) = self.selected.clone() else {
            return;
        };
        let Some(provider) = self.connections.read(cx).cicd(self.profile.id) else {
            return;
        };

        self.triggering = true;
        self.status = None;
        cx.notify();

        let trigger_job = job.clone();
        let task = runtime::spawn_io(
            cx,
            async move { provider.trigger_build(&trigger_job).await },
        );
        self.trigger_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.triggering = false;
                match result {
                    Ok(outcome) => {
                        let text = match outcome.queue_url {
                            Some(url) => format!("Build queued: {url}"),
                            None => "Build queued".to_string(),
                        };
                        this.report(StatusMessage::success(text), cx);
                        this.load_builds(job.clone(), window, cx);
                    }
                    Err(err) => this.set_error(format!("Could not trigger the build: {err}"), cx),
                }
                cx.notify();
            });
        }));
    }

    /// Emits the log request the workspace turns into a [`crate::panels::LogPanel`].
    fn open_console(&mut self, build: &BuildSummary, cx: &mut Context<Self>) {
        let Some(job) = self.selected.clone() else {
            return;
        };
        let title = format!("{} #{}", short_job(&job), build.number);
        let target = LogTarget::new(build.number.to_string())
            .with_kind(ResourceKind::Other("Build".to_string()))
            .with_namespace(job);
        cx.emit(CiCdPanelEvent::OpenLogs {
            connection_id: self.profile.id,
            target,
            title,
        });
    }

    fn report(&mut self, message: StatusMessage, cx: &mut Context<Self>) {
        self.profiles.update(cx, |model, cx| {
            model.set_status(message.clone(), cx);
        });
        self.status = Some(message);
        cx.notify();
    }

    fn set_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.report(StatusMessage::error(message), cx);
    }

    fn stop_tasks(&mut self) {
        self.list_task = None;
        self.builds_task = None;
        self.trigger_task = None;
        self.loading = false;
        self.builds_loading = false;
        self.triggering = false;
        self.generation = self.generation.wrapping_add(1);
        self.builds_generation = self.builds_generation.wrapping_add(1);
    }

    fn session_status(&self, cx: &App) -> ConnectionStatus {
        self.connections.read(cx).status(self.profile.id)
    }

    #[cfg(test)]
    pub(crate) fn job_count(&self) -> usize {
        self.jobs.len()
    }

    #[cfg(test)]
    pub(crate) fn build_count(&self) -> usize {
        self.builds.len()
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let connected = self.session_status(cx) == ConnectionStatus::Ready;
        let prod = self.profile.environment == Environment::Prod;
        let can_trigger = !self.read_only && self.selected.is_some() && !self.triggering;

        let crumb_count = folder_breadcrumbs(&self.folder).len();
        let mut crumbs = h_flex()
            .h_full()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .gap_1()
            .items_center()
            .child(
                div()
                    .id("cicd-crumb-root")
                    .flex()
                    .h_full()
                    .items_center()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(if self.folder.is_empty() {
                        theme.foreground
                    } else {
                        theme.muted_foreground
                    })
                    .when(self.folder.is_empty(), |this| this.font_medium())
                    .cursor_pointer()
                    .hover(|this| this.text_color(theme.foreground))
                    .child("Jobs")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.navigate(String::new(), window, cx)),
                    ),
            );
        for (index, (label, full)) in folder_breadcrumbs(&self.folder).into_iter().enumerate() {
            let target = full.clone();
            let is_last = index + 1 == crumb_count;
            crumbs = crumbs
                .child(
                    div()
                        .flex()
                        .h_full()
                        .items_center()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.6))
                        .child("/"),
                )
                .child(
                    div()
                        .id(("cicd-crumb", index))
                        .flex()
                        .h_full()
                        .items_center()
                        .flex_shrink_0()
                        .max_w(px(150.))
                        .truncate()
                        .text_xs()
                        .text_color(if is_last {
                            theme.foreground
                        } else {
                            theme.muted_foreground
                        })
                        .when(is_last, |this| this.font_medium())
                        .cursor_pointer()
                        .hover(|this| this.text_color(theme.foreground))
                        .child(label)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.navigate(target.clone(), window, cx);
                        })),
                );
        }

        let trigger = Button::new("cicd-trigger")
            .small()
            .icon(IconName::Play)
            .label("Trigger Build")
            .loading(self.triggering)
            .disabled(!can_trigger)
            .tooltip("Queue a new build of the selected job")
            .on_click(cx.listener(|this, _, window, cx| this.trigger(window, cx)));
        let trigger = if prod {
            trigger.danger()
        } else {
            trigger.primary()
        };
        let toolbar_bg = self
            .profile
            .color
            .map(|color| connection_color::toolbar_tint(color, theme.is_dark()))
            .unwrap_or_else(|| theme.secondary.opacity(0.5));

        h_flex()
            .id("cicd-toolbar")
            .debug_selector(|| "cicd-toolbar".to_string())
            .h(TOOLBAR_HEIGHT)
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .overflow_hidden()
            .px_2()
            .gap_2()
            .items_center()
            .bg(toolbar_bg)
            .border_b_1()
            .border_color(theme.border)
            .child(
                Button::new("cicd-back")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronLeft)
                    .accessibility_label("Back")
                    .tooltip("Go to the parent folder")
                    .disabled(self.folder.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| this.go_back(window, cx))),
            )
            .child(crumbs)
            .child(
                Button::new("cicd-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .accessibility_label("Refresh")
                    .tooltip("Reload the job list and the selected builds")
                    .loading(self.loading)
                    .disabled(!connected)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.load_jobs(window, cx);
                        if let Some(job) = this.selected.clone() {
                            this.load_builds(job, window, cx);
                        }
                    })),
            )
            .child(trigger)
            .when(self.read_only, |this| {
                this.child(Tag::danger().small().child("READ-ONLY"))
            })
            .into_any_element()
    }

    fn render_jobs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        if self.jobs.is_empty() {
            return v_flex()
                .id("cicd-empty")
                .debug_selector(|| "cicd-empty".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .when(self.loading, |this| this.child(Spinner::new().small()))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(if self.loading {
                            "Loading jobs…".to_string()
                        } else {
                            "This folder has no jobs.".to_string()
                        }),
                )
                .into_any_element();
        }

        let jobs = Rc::new(self.jobs.clone());
        let selected = self.selected.clone();
        let entity = cx.entity().downgrade();
        let item_count = jobs.len();
        uniform_list("cicd-rows", item_count, move |range, _window, cx| {
            range
                .map(|index| {
                    let job = jobs[index].clone();
                    let is_selected = selected.as_deref() == Some(job.full_name.as_str());
                    let theme = cx.theme().clone();
                    let icon = if job.is_folder {
                        Lucide::Folder
                    } else {
                        Lucide::Bot
                    };
                    let tone = status_color(job.status.status_level(), &theme);
                    let mut row = h_flex()
                        .id(("cicd-row", index))
                        .test_support()
                        .h(ROW_HEIGHT)
                        .w_full()
                        .min_w_0()
                        .px_2()
                        .gap_2()
                        .items_center()
                        .text_xs()
                        .cursor_pointer()
                        .when(is_selected, |this| this.bg(theme.list_active))
                        .when(!is_selected, |this| {
                            this.hover(|this| this.bg(theme.list_hover))
                        })
                        .child(Icon::from(icon).xsmall().text_color(if job.is_folder {
                            theme.warning
                        } else {
                            theme.muted_foreground
                        }))
                        .when(!job.is_folder, |this| {
                            this.child(div().size(px(6.)).rounded_full().flex_shrink_0().bg(tone))
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .whitespace_nowrap()
                                .child(job.name.clone()),
                        )
                        .when_some(job.last_build, |this, number| {
                            this.child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("#{number}")),
                            )
                        });

                    let selected_job = job.clone();
                    let entity = entity.clone();
                    row = row.on_click(move |_, window, cx| {
                        let job = selected_job.clone();
                        let _ = entity.update(cx, |this, cx| this.select_job(&job, window, cx));
                    });
                    row.into_any_element()
                })
                .collect::<Vec<_>>()
        })
        .track_scroll(&self.scroll)
        .size_full()
        .into_any_element()
    }

    fn render_builds(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(job) = self.selected.clone() else {
            return v_flex()
                .id("cicd-builds-empty")
                .debug_selector(|| "cicd-builds-empty".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Select a job to see its builds"),
                )
                .into_any_element();
        };

        let mut header = h_flex()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .gap_2()
            .items_center()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .whitespace_nowrap()
                    .text_sm()
                    .font_semibold()
                    .child(short_job(&job).to_string()),
            );
        if let Some(status) = self.selected_status {
            header = header.child(Tag::secondary().small().child(status.label()));
        }
        if self.builds_loading {
            header = header.child(Spinner::new().xsmall());
        }
        if let Some(failed_number) = self.newest_failed_build_number() {
            header = header.child(
                Button::new("cicd-investigate-build-ai")
                    .ghost()
                    .xsmall()
                    .icon(Icon::from(Lucide::Sparkles).xsmall())
                    .label("Why did this build fail?")
                    .tooltip("Ask Copilot to investigate the newest failed build")
                    .debug_selector(|| "cicd-investigate-build-ai".to_string())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.emit(CiCdPanelEvent::OpenCopilot {
                            focus: AgentFocus::Build {
                                connection: this.profile.id,
                                job: this.selected.clone().or_else(|| this.pending_focus.clone()),
                                number: Some(failed_number),
                            },
                            prompt: "Investigate why this Jenkins build failed. Check build details, commits, and the tail of the build log.".to_string(),
                        });
                    })),
            );
        }

        let mut list = v_flex().gap_1().p_2();
        if self.builds.is_empty() {
            list = list.child(
                div()
                    .p_3()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if self.builds_loading {
                        "Loading builds…".to_string()
                    } else {
                        "No builds yet.".to_string()
                    }),
            );
        }
        for (index, build) in self.builds.iter().enumerate() {
            let tone = status_color(build.status.status_level(), &theme);
            let duration = match build.duration_ms {
                Some(duration) => human_duration(duration),
                None if build.building => "running".to_string(),
                None => "—".to_string(),
            };
            list = list.child(
                h_flex()
                    .id(("cicd-build", index))
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .px_2()
                    .py_1()
                    .rounded(theme.radius)
                    .hover(|this| this.bg(theme.list_hover))
                    .child(div().size(px(6.)).rounded_full().flex_shrink_0().bg(tone))
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(theme.mono_font_family.clone())
                            .child(format!("#{}", build.number)),
                    )
                    .child(Tag::secondary().small().child(build.status.label()))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(theme.muted_foreground)
                            .child(duration),
                    )
                    .child(div().flex_1().min_w_0())
                    .child(
                        Button::new(("cicd-console", index))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::SquareTerminal)
                            .label("Console Log")
                            .tooltip("Open the build console")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(build) = this.builds.get(index).cloned() {
                                    this.open_console(&build, cx);
                                }
                            })),
                    ),
            );
        }

        v_flex()
            .id("cicd-builds")
            .debug_selector(|| "cicd-builds".to_string())
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_x_hidden()
            .border_l_1()
            .border_color(theme.border)
            .child(header)
            .child(
                div()
                    .id("cicd-builds-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .min_w_0()
                    .overflow_scroll()
                    .overflow_x_hidden()
                    .child(list),
            )
            .into_any_element()
    }

    fn render_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let list = self.render_jobs(cx);
        let builds = self.render_builds(cx);

        let left = v_flex()
            .size_full()
            .min_h_0()
            .bg(theme.background)
            .child(list);

        h_resizable("cicd-split")
            .child(
                resizable_panel()
                    .size_range(px(60.)..Pixels::MAX)
                    .child(left),
            )
            .child(
                resizable_panel()
                    .size(px(420.))
                    .size_range(px(60.)..px(640.))
                    .child(builds),
            )
            .into_any_element()
    }
}

/// Normalizes a Jenkins folder path (`/team/` → `team`).
fn normalize_folder(folder: &str) -> String {
    folder
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// Parent folder of a job or folder path.
fn parent_folder(path: &str) -> String {
    path.rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
        .unwrap_or_default()
}

/// One label per nested folder, with the full folder path it navigates to.
fn folder_breadcrumbs(folder: &str) -> Vec<(String, String)> {
    let mut crumbs = Vec::new();
    let mut full = String::new();
    for segment in folder.split('/').filter(|segment| !segment.is_empty()) {
        if !full.is_empty() {
            full.push('/');
        }
        full.push_str(segment);
        crumbs.push((segment.to_string(), full.clone()));
    }
    crumbs
}

/// Short display name of a job path.
fn short_job(job: &str) -> &str {
    job.rsplit('/').next().unwrap_or(job)
}

/// Color of a status level bucket.
fn status_color(level: StatusLevel, theme: &gpui_kit::component::Theme) -> Hsla {
    match level {
        StatusLevel::Ok => theme.success,
        StatusLevel::Progressing => theme.primary,
        StatusLevel::Warning => theme.warning,
        StatusLevel::Error => theme.danger,
        StatusLevel::Unknown => theme.muted_foreground,
    }
}

impl Focusable for CiCdPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<CiCdPanelEvent> for CiCdPanel {}
impl EventEmitter<PanelEvent> for CiCdPanel {}

impl BasePanel for CiCdPanel {
    fn panel_name(&self) -> &'static str {
        "CiCdPanel"
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active && self.needs_connect {
            self.needs_connect = false;
            self.connect(window, cx);
        }
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.stop_tasks();
        let id = self.profile.id;
        self.connections
            .update(cx, |manager, _| manager.release_lease(id));
        cx.emit(CiCdPanelEvent::Closed(id));
    }
}

impl DockPanel for CiCdPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(SharedString::from(self.profile.name.clone()))
    }

    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().is_dark();
        h_flex()
            .gap_2()
            .items_center()
            .child(service_brand_icon(self.profile.kind, px(16.)))
            .when_some(self.profile.color, |this, color| {
                this.child(connection_color::swatch(color, is_dark))
            })
            .child(self.profile.name.clone())
    }
}

impl Render for CiCdPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let toolbar = self.render_toolbar(cx);
        let body = self.render_body(cx);
        let warning = self.render_warning(cx);
        let banner = self.render_banner(cx);
        let status = self.render_status(cx);

        v_flex()
            .id("cicd-panel")
            .debug_selector(|| "cicd-panel".to_string())
            .key_context("CiCdPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .when_some(
                connection_color::accent_bar(self.profile.color, theme.is_dark()),
                |this, bar| this.child(bar),
            )
            .child(toolbar)
            .when_some(warning, |this, warning| this.child(warning))
            .when_some(banner, |this, banner| this.child(banner))
            .child(
                div()
                    .id("cicd-body")
                    .debug_selector(|| "cicd-body".to_string())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(body),
            )
            .child(status)
    }
}

impl CiCdPanel {
    fn render_warning(&self, cx: &App) -> Option<AnyElement> {
        if self.profile.environment != Environment::Prod {
            return None;
        }
        let theme = cx.theme().clone();
        Some(
            h_flex()
                .gap_2()
                .items_start()
                .w_full()
                .min_w_0()
                .px_3()
                .py_1p5()
                .flex_shrink_0()
                .bg(theme.danger.opacity(0.12))
                .border_b_1()
                .border_color(theme.danger)
                .text_xs()
                .text_color(theme.danger)
                .child(IconName::TriangleAlert)
                .child(
                    div().flex_1().min_w_0().child(
                        "Production pipeline — triggering a build deploys the real pipeline.",
                    ),
                )
                .into_any_element(),
        )
    }

    fn render_banner(&self, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        if self.missing {
            return Some(
                h_flex()
                    .gap_2()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .flex_shrink_0()
                    .bg(theme.danger.opacity(0.1))
                    .text_sm()
                    .text_color(theme.danger)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child("This connection profile was deleted."),
                    )
                    .into_any_element(),
            );
        }
        match self.session_status(cx) {
            ConnectionStatus::Failed(message) => Some(
                h_flex()
                    .gap_2()
                    .items_start()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .flex_shrink_0()
                    .bg(theme.danger.opacity(0.1))
                    .border_b_1()
                    .border_color(theme.danger)
                    .child(IconName::TriangleAlert)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(theme.danger)
                            .child(message),
                    )
                    .into_any_element(),
            ),
            ConnectionStatus::Connecting => Some(
                h_flex()
                    .gap_2()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_1p5()
                    .flex_shrink_0()
                    .bg(theme.secondary.opacity(0.4))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(Spinner::new().xsmall())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("Connecting to {}…", self.profile.name)),
                    )
                    .into_any_element(),
            ),
            ConnectionStatus::Idle | ConnectionStatus::Ready => None,
        }
    }

    fn render_status(&self, cx: &App) -> AnyElement {
        let theme = cx.theme().clone();
        let mut strip = h_flex()
            .id("cicd-status")
            .debug_selector(|| "cicd-status".to_string())
            .gap_2()
            .items_center()
            .px_2()
            .h(px(26.))
            .w_full()
            .flex_shrink_0()
            .overflow_hidden()
            .bg(theme.secondary.opacity(0.5))
            .border_t_1()
            .border_color(theme.border)
            .text_xs();

        if let Some(status) = &self.status {
            let color = if status.is_error {
                theme.danger
            } else {
                theme.muted_foreground
            };
            strip = strip.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(color)
                    .child(status.text.clone()),
            );
        } else {
            let text = match self.session_status(cx) {
                ConnectionStatus::Ready => format!("{} jobs", self.jobs.len()),
                ConnectionStatus::Connecting => "Connecting…".to_string(),
                ConnectionStatus::Idle | ConnectionStatus::Failed(_) => "Not connected".to_string(),
            };
            strip = strip.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(text),
            );
        }

        strip
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(theme.muted_foreground)
                    .child(if self.folder.is_empty() {
                        "root".to_string()
                    } else {
                        self.folder.clone()
                    }),
            )
            .into_any_element()
    }
}

/// Service kinds served by [`CiCdPanel`].
pub fn is_cicd_kind(kind: ServiceKind) -> bool {
    kind == ServiceKind::Jenkins
}

#[cfg(test)]
mod tests {
    use super::{folder_breadcrumbs, is_cicd_kind, normalize_folder, parent_folder, short_job};
    use kestrel_core::ServiceKind;

    #[test]
    fn only_jenkins_uses_the_cicd_panel() {
        assert!(is_cicd_kind(ServiceKind::Jenkins));
        for kind in ServiceKind::ALL {
            if kind != ServiceKind::Jenkins {
                assert!(!is_cicd_kind(kind), "{kind:?} must not use the CICD panel");
            }
        }
    }

    #[test]
    fn folders_normalize_and_walk_back_to_the_root() {
        assert_eq!(normalize_folder("/team/deploy/"), "team/deploy");
        assert_eq!(normalize_folder(""), "");
        assert_eq!(parent_folder("team/deploy"), "team");
        assert_eq!(parent_folder("deploy"), "");
        assert_eq!(short_job("team/deploy"), "deploy");
        assert_eq!(short_job("deploy"), "deploy");
    }

    #[test]
    fn breadcrumbs_target_every_nested_folder() {
        assert_eq!(
            folder_breadcrumbs("team/deploy"),
            vec![
                ("team".to_string(), "team".to_string()),
                ("deploy".to_string(), "team/deploy".to_string()),
            ]
        );
        assert!(folder_breadcrumbs("").is_empty());
    }
}

#[cfg(test)]
mod panel_tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use gpui_kit::component::Root;
    use gpui_kit::component::dock::BasePanel as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext, px};
    use kestrel_core::{
        AuthMethod, BuildStatus, BuildSummary, CiCdProvider, ConnectionProfile, ConnectionProvider,
        CoreResult, Environment, JobSummary, ProviderFactory, SecretKey, SecretStore, ServiceKind,
        TriggerOutcome,
    };
    use uuid::Uuid;

    use super::{CiCdPanel, CiCdPanelEvent};
    use crate::connections::{ConnectionManager, ConnectionStatus};
    use crate::panels::test_support;
    use crate::session::SavedTab;
    use crate::state::ProfilesModel;

    /// Jenkins stand-in with one folder and two jobs.
    struct FakeCi {
        profile: ConnectionProfile,
        triggers: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ConnectionProvider for FakeCi {
        fn id(&self) -> Uuid {
            self.profile.id
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::Jenkins
        }

        fn read_only(&self) -> bool {
            self.profile.read_only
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
    }

    #[async_trait]
    impl CiCdProvider for FakeCi {
        async fn list_jobs(&self, folder: Option<&str>) -> CoreResult<Vec<JobSummary>> {
            Ok(match folder {
                Some("team") => vec![JobSummary {
                    name: "release".to_string(),
                    full_name: "team/release".to_string(),
                    is_folder: false,
                    status: BuildStatus::Unstable,
                    last_build: Some(3),
                }],
                _ => vec![
                    JobSummary {
                        name: "team".to_string(),
                        full_name: "team".to_string(),
                        is_folder: true,
                        status: BuildStatus::Unknown,
                        last_build: None,
                    },
                    JobSummary {
                        name: "deploy".to_string(),
                        full_name: "deploy".to_string(),
                        is_folder: false,
                        status: BuildStatus::Success,
                        last_build: Some(7),
                    },
                ],
            })
        }

        async fn list_builds(
            &self,
            job_path: &str,
            _limit: usize,
        ) -> CoreResult<Vec<BuildSummary>> {
            let (number, failed_number) = if job_path == "team/release" {
                (3, 2)
            } else {
                (7, 6)
            };
            Ok(vec![
                BuildSummary {
                    number,
                    status: BuildStatus::Success,
                    building: false,
                    timestamp_ms: Some(1_700_000_000_000),
                    duration_ms: Some(195_000),
                    display_name: Some(format!("#{number}")),
                },
                BuildSummary {
                    number: failed_number,
                    status: BuildStatus::Failure,
                    building: false,
                    timestamp_ms: Some(1_699_991_360_000),
                    duration_ms: Some(120_000),
                    display_name: Some(format!("#{failed_number}")),
                },
            ])
        }

        async fn trigger_build(&self, _job_path: &str) -> CoreResult<TriggerOutcome> {
            self.triggers.fetch_add(1, Ordering::SeqCst);
            Ok(TriggerOutcome {
                queue_url: Some("queue/item/7".to_string()),
            })
        }
    }

    struct FakeCiFactory {
        triggers: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ProviderFactory for FakeCiFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Jenkins
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(FakeCi {
                profile: profile.clone(),
                triggers: self.triggers.clone(),
            }))
        }
    }

    fn profile() -> ConnectionProfile {
        ConnectionProfile::new(
            "ci",
            ServiceKind::Jenkins,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::ApiToken {
                username: Some("kestrel".to_string()),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        )
    }

    fn build_panel(
        cx: &mut TestAppContext,
    ) -> (Entity<CiCdPanel>, Arc<AtomicUsize>, &mut VisualTestContext) {
        let triggers = Arc::new(AtomicUsize::new(0));
        cx.executor().allow_parking();
        cx.update(|cx| {
            test_support::install_services(
                cx,
                Arc::new(FakeCiFactory {
                    triggers: triggers.clone(),
                }),
            )
        });

        let captured: Rc<RefCell<Option<Entity<CiCdPanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profile = profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| CiCdPanel::new(profile, profiles, connections, window, cx));
            capture.borrow_mut().replace(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the CICD panel");
        (panel, triggers, vcx)
    }

    fn settle(cx: &mut VisualTestContext, mut ready: impl FnMut(&mut VisualTestContext) -> bool) {
        for _ in 0..600 {
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cx.run_until_parked();
        assert!(ready(cx), "the CICD panel did not settle");
    }

    #[gpui_kit::test]
    fn panel_lists_jobs_builds_triggers_and_emits_console_requests(cx: &mut TestAppContext) {
        let (panel, triggers, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.jobs.len() == 2)
        });

        vcx.update(|window, cx| window.render_frame(cx));
        let toolbar = vcx
            .debug_bounds("cicd-toolbar")
            .expect("the toolbar records its bounds");
        assert!(
            toolbar.size.height <= px(44.),
            "the CICD toolbar must stay a single 40px row, got {:?}",
            toolbar.size.height
        );
        assert!(
            vcx.debug_bounds("cicd-body").is_some(),
            "the body renders below the toolbar"
        );

        let job = panel.read_with(vcx, |panel, _| {
            panel
                .jobs
                .iter()
                .find(|job| job.full_name == "deploy")
                .cloned()
                .expect("the root lists the deploy job")
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.select_job(&job, window, cx));
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.builds.len() == 2)
        });

        let events = Rc::new(RefCell::new(Vec::new()));
        let events_for_subscription = events.clone();
        let _subscription = vcx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &CiCdPanelEvent, _| {
                events_for_subscription.borrow_mut().push(event.clone());
            })
        });

        let build = panel.read_with(vcx, |panel, _| {
            panel.builds.first().cloned().expect("a build is listed")
        });
        let profile_id = panel.read_with(vcx, |panel, _| panel.profile().id);
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| panel.open_console(&build, cx));
        });
        match events.borrow().as_slice() {
            [
                CiCdPanelEvent::OpenLogs {
                    connection_id,
                    target,
                    title,
                },
            ] => {
                assert_eq!(*connection_id, profile_id);
                assert_eq!(target.namespace.as_deref(), Some("deploy"));
                assert_eq!(target.name, "7");
                assert_eq!(title, "deploy #7");
            }
            other => panic!("expected one OpenLogs event, got {other:?}"),
        }

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.trigger(window, cx));
        });
        settle(vcx, |vcx| {
            triggers.load(Ordering::SeqCst) == 1
                && panel.read_with(vcx, |panel, _cx| {
                    panel.status.as_ref().is_some_and(|status| !status.is_error)
                })
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.focus_job("team/release".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.folder == "team"
                    && panel.selected.as_deref() == Some("team/release")
                    && panel.jobs.iter().any(|job| job.full_name == "team/release")
            })
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.focus_job("team".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.folder == "team"
                    && panel.selected.is_none()
                    && panel.jobs.iter().any(|job| job.full_name == "team/release")
            })
        });
    }

    #[gpui_kit::test]
    fn restored_panel_preserves_folder_and_job_across_the_first_connect(cx: &mut TestAppContext) {
        let triggers = Arc::new(AtomicUsize::new(0));
        cx.executor().allow_parking();
        cx.update(|cx| {
            test_support::install_services(
                cx,
                Arc::new(FakeCiFactory {
                    triggers: triggers.clone(),
                }),
            )
        });

        let captured: Rc<RefCell<Option<Entity<CiCdPanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profile = profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| {
                CiCdPanel::restored(
                    profile,
                    profiles,
                    connections,
                    "team".to_string(),
                    Some("team/release".to_string()),
                    window,
                    cx,
                )
            });
            capture.borrow_mut().replace(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the CICD panel");
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());

        vcx.run_until_parked();
        assert_eq!(
            connections.read_with(vcx, |manager, _| manager.status(id)),
            ConnectionStatus::Idle,
            "building a restored panel must not connect"
        );
        assert_eq!(
            connections.read_with(vcx, |manager, _| manager.lease_count(id)),
            1
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.folder.clone()),
            "team"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.pending_focus.clone()),
            Some("team/release".to_string())
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.saved_tab(cx)),
            SavedTab::CiCd {
                connection_id: id,
                folder: "team".to_string(),
                job: Some("team/release".to_string())
            }
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.set_active(true, window, cx));
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.folder == "team"
                    && panel.selected.as_deref() == Some("team/release")
                    && panel.jobs.iter().any(|job| job.full_name == "team/release")
                    && panel.builds.len() == 2
            })
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.folder.clone()),
            "team",
            "the first connect must preserve the restored folder"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.saved_tab(cx)),
            SavedTab::CiCd {
                connection_id: id,
                folder: "team".to_string(),
                job: Some("team/release".to_string())
            }
        );
    }

    #[gpui_kit::test]
    fn investigate_build_button_emits_open_copilot(cx: &mut TestAppContext) {
        let (panel, _triggers, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.jobs.len() == 2)
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.debug_bounds("cicd-investigate-build-ai").is_none(),
            "the build investigation button appears only once builds are listed"
        );

        let job = panel.read_with(vcx, |panel, _| {
            panel
                .jobs
                .iter()
                .find(|job| job.full_name == "deploy")
                .cloned()
                .expect("the root lists the deploy job")
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.select_job(&job, window, cx));
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.builds.len() == 2)
        });

        let events = Rc::new(RefCell::new(Vec::new()));
        let events_for_subscription = events.clone();
        let _subscription = vcx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &CiCdPanelEvent, _| {
                events_for_subscription.borrow_mut().push(event.clone());
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("cicd-investigate-build-ai").is_some());
        let expected_focus = {
            let profile_id = panel.read_with(vcx, |panel, _| panel.profile().id);
            kestrel_core::AgentFocus::Build {
                connection: profile_id,
                job: Some("deploy".to_string()),
                number: Some(6),
            }
        };

        vcx.update(|window, cx| {
            window.click("cicd-investigate-build-ai", cx);
        });
        let borrowed = events.borrow();
        let open = borrowed
            .iter()
            .find_map(|event| match event {
                CiCdPanelEvent::OpenCopilot { focus, prompt } => Some((focus, prompt)),
                _ => None,
            })
            .expect("clicking the build AI button emits OpenCopilot");
        assert_eq!(open.0, &expected_focus);
        assert_eq!(
            open.1,
            "Investigate why this Jenkins build failed. Check build details, commits, and the tail of the build log."
        );
    }
}
