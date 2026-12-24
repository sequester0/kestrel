//! Right-side AI Copilot island.
//!
//! The panel owns the conversation UI and talks to [`AiAssistant::run_agent`] through a strict
//! single-environment [`AgentScope`]. SQL proposals and approvals are surfaced as reviewable UI
//! cards; the panel never executes SQL itself.

pub mod message_view;
pub mod model;
pub mod scope_bar;
pub mod sql_card;
pub mod tool_trace;

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::provider::mpsc;
use kestrel_core::{
    AgentEvent, AgentFocus, AgentLimits, AgentOutcome, AgentPolicy, AgentRequest, AgentScope,
    AiAssistant, ApprovalDecision, ApprovalKind, ChatRole, ChatTurn, ConnectionProfile, CoreError,
    CoreResult, Environment, Evidence, ProviderRegistry, SavedCopilotConversation,
    SavedCopilotTurn, ScopedConnection, SecretStore,
};
use uuid::Uuid;

use crate::connections::{ConnectionEvent, ConnectionManager};
use crate::icons::Lucide;
use crate::runtime;
use crate::state::{AppServices, ProfilesEvent, ProfilesModel, StatusMessage};

pub use model::{CopilotEvent, CopilotTurn, PendingApproval, ToolStepState, ToolStepView};

/// Status notice shown when a quick action cannot start while another run is active.
pub(crate) const COPILOT_BUSY_NOTICE: &str = "Copilot is busy — stop the current run first";

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn conversation_title(turns: &[CopilotTurn]) -> String {
    let raw = turns
        .iter()
        .find_map(|turn| match turn {
            CopilotTurn::User { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
        .unwrap_or_default();
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        "Copilot conversation".to_string()
    } else {
        // The history store redacts secrets before truncating the title.
        normalized
    }
}

fn focused_connection_id(focus: &AgentFocus) -> Option<Uuid> {
    match focus {
        AgentFocus::General => None,
        AgentFocus::Sql { connection, .. }
        | AgentFocus::Queue { connection, .. }
        | AgentFocus::Resource { connection, .. }
        | AgentFocus::Key { connection, .. }
        | AgentFocus::Object { connection, .. }
        | AgentFocus::Build { connection, .. }
        | AgentFocus::Document { connection, .. } => Some(*connection),
    }
}

fn tool_step_summary(step: &ToolStepView) -> Option<String> {
    match &step.state {
        ToolStepState::Finished {
            evidence,
            elapsed_ms,
        } => Some(format!(
            "[{}] {}: {} ({} ms)",
            evidence.id, step.label, evidence.title, elapsed_ms
        )),
        ToolStepState::Running | ToolStepState::Failed(_) => None,
    }
}

fn saved_turn_from_view(turn: &CopilotTurn) -> SavedCopilotTurn {
    match turn {
        CopilotTurn::User { text } => SavedCopilotTurn {
            role: ChatRole::User,
            text: text.clone(),
            tool_summaries: Vec::new(),
        },
        CopilotTurn::Assistant {
            text, tool_steps, ..
        } => SavedCopilotTurn {
            role: ChatRole::Assistant,
            text: text.clone(),
            tool_summaries: tool_steps.iter().filter_map(tool_step_summary).collect(),
        },
    }
}

fn restore_saved_turns(turns: Vec<SavedCopilotTurn>) -> Vec<CopilotTurn> {
    turns
        .into_iter()
        .enumerate()
        .map(|(turn_ix, turn)| match turn.role {
            ChatRole::User => CopilotTurn::user(turn.text),
            ChatRole::Assistant => {
                let tool_steps = turn
                    .tool_summaries
                    .into_iter()
                    .enumerate()
                    .map(|(step_ix, summary)| restore_tool_step(turn_ix, step_ix, summary))
                    .collect();
                CopilotTurn::Assistant {
                    status: None,
                    tool_steps,
                    pending_approvals: VecDeque::new(),
                    proposals: Vec::new(),
                    text: turn.text,
                    error: None,
                }
            }
        })
        .collect()
}

fn restore_tool_step(turn_ix: usize, step_ix: usize, summary: String) -> ToolStepView {
    let (evidence_id, label) = match summary
        .strip_prefix('[')
        .and_then(|rest| rest.split_once("] ").filter(|(id, _)| !id.is_empty()))
    {
        Some((id, rest)) => (id.to_string(), rest.to_string()),
        None => (format!("H{}-{}", turn_ix + 1, step_ix + 1), summary),
    };
    ToolStepView {
        call_id: format!("history-{turn_ix}-{step_ix}"),
        label: label.clone(),
        state: ToolStepState::Finished {
            evidence: Evidence {
                id: evidence_id,
                connection: None,
                title: label.clone(),
                body: String::new(),
                truncated: false,
            },
            elapsed_ms: 0,
        },
        expanded: false,
    }
}

/// Stateful AI Copilot panel.
pub struct CopilotPanel {
    pub(super) profiles: Entity<ProfilesModel>,
    pub(super) connections: Entity<ConnectionManager>,
    pub(super) ai: Arc<dyn AiAssistant>,
    providers: Arc<ProviderRegistry>,
    secrets: Arc<dyn SecretStore>,
    pub(super) environment: Option<Environment>,
    pub(super) active_connection: Option<Uuid>,
    active_database: Option<String>,
    focus: Option<AgentFocus>,
    pub(super) selected_connections: BTreeSet<Uuid>,
    defaulted_connections: HashSet<Uuid>,
    /// User approved Prod probes for the current chat conversation.
    approved_prod_probes: bool,
    /// User approved reading Prod logs for the current chat conversation.
    approved_prod_logs: bool,
    /// User approved reading Prod data values for the current chat conversation.
    approved_prod_data: bool,
    conversation_id: String,
    history_open: bool,
    pub(super) scope_picker_open: bool,
    saved_history: Vec<SavedCopilotConversation>,
    history_load_seq: u64,
    turns: Vec<CopilotTurn>,
    prompt: Entity<InputState>,
    running: Option<kestrel_core::CancellationToken>,
    active_turn: Option<usize>,
    run_seq: u64,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<CopilotEvent> for CopilotPanel {}

impl CopilotPanel {
    /// Creates the Copilot panel backed by the globally installed services.
    pub fn new(
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let services = AppServices::global(cx);
        let ai = services.ai.clone();
        let providers = services.providers.clone();
        let secrets = services.secrets.clone();
        let prompt =
            cx.new(|cx| InputState::new(window, cx).placeholder("Ask about your schema or data…"));
        let focus_handle = cx.focus_handle();

        let mut this = Self {
            profiles,
            connections,
            ai,
            providers,
            secrets,
            environment: None,
            active_connection: None,
            active_database: None,
            focus: None,
            selected_connections: BTreeSet::new(),
            defaulted_connections: HashSet::new(),
            approved_prod_probes: false,
            approved_prod_logs: false,
            approved_prod_data: false,
            conversation_id: Uuid::new_v4().to_string(),
            history_open: false,
            scope_picker_open: false,
            saved_history: Vec::new(),
            history_load_seq: 0,
            turns: Vec::new(),
            prompt,
            running: None,
            active_turn: None,
            run_seq: 0,
            focus_handle,
            _subscriptions: Vec::new(),
        };

        let prompt = this.prompt.clone();
        let prompt_subscription = cx.subscribe_in(
            &prompt,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(
                    event,
                    InputEvent::PressEnter {
                        secondary: false,
                        shift: false,
                    }
                ) && this.running.is_none()
                {
                    this.send_prompt(window, cx);
                }
            },
        );
        this._subscriptions.push(prompt_subscription);

        let profiles = this.profiles.clone();
        let profiles_subscription = cx.subscribe(&profiles, |this, _, _: &ProfilesEvent, cx| {
            this.refresh_scope_defaults(cx);
            cx.notify();
        });
        this._subscriptions.push(profiles_subscription);

        let connections = this.connections.clone();
        let connections_subscription =
            cx.subscribe(&connections, |this, _, _: &ConnectionEvent, cx| {
                this.refresh_scope_defaults(cx);
                cx.notify();
            });
        this._subscriptions.push(connections_subscription);

        this
    }

    /// Current conversation turns.
    pub fn turns(&self) -> &[CopilotTurn] {
        &self.turns
    }

    /// Environment currently scoped into the conversation.
    pub fn environment(&self) -> Option<Environment> {
        self.environment
    }

    /// Profiles currently selected as sources for the next request.
    pub fn selected_connections(&self) -> &BTreeSet<Uuid> {
        &self.selected_connections
    }

    /// Prompt input state, exposed for UI tests and focus management.
    pub fn prompt_input(&self) -> Entity<InputState> {
        self.prompt.clone()
    }

    /// Whether an agent run is currently active.
    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Stable id of the current conversation, persisted with saved history.
    pub fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    /// Whether the inline history drawer is open.
    pub fn history_open(&self) -> bool {
        self.history_open
    }

    /// Updates the active workspace tab context.
    ///
    /// Switching to a different environment resets the conversation so TEST and PROD history can
    /// never be mixed.
    pub fn set_context(
        &mut self,
        env: Option<Environment>,
        active_connection: Option<Uuid>,
        active_database: Option<String>,
        focus: Option<AgentFocus>,
        cx: &mut Context<Self>,
    ) {
        let env_changed = self.environment != env;
        if env_changed {
            self.reset_conversation();
            self.environment = env;
            self.selected_connections.clear();
            self.defaulted_connections.clear();
            self.scope_picker_open = false;
            if self.history_open {
                self.reload_history(cx);
            }
        }
        self.active_connection = active_connection;
        self.active_database = active_database;
        self.focus = focus;
        self.refresh_scope_defaults(cx);
        cx.notify();
    }

    fn reset_conversation(&mut self) {
        if let Some(token) = self.running.take() {
            token.cancel();
        }
        self.run_seq = self.run_seq.wrapping_add(1);
        self.active_turn = None;
        self.approved_prod_probes = false;
        self.approved_prod_logs = false;
        self.approved_prod_data = false;
        self.conversation_id = Uuid::new_v4().to_string();
        self.turns.clear();
    }

    fn refresh_scope_defaults(&mut self, cx: &App) {
        let Some(environment) = self.environment else {
            self.selected_connections.clear();
            self.defaulted_connections.clear();
            return;
        };
        let active = self.active_connection;
        let candidates: Vec<(Uuid, bool)> = {
            let model = self.profiles.read(cx);
            let connections = self.connections.read(cx);
            model
                .profiles
                .iter()
                .filter(|profile| profile.environment == environment)
                .map(|profile| {
                    let is_default = active == Some(profile.id)
                        || connections.is_connected(profile.id)
                        || connections.has_live_session(profile.id);
                    (profile.id, is_default)
                })
                .collect()
        };
        let mut valid = BTreeSet::new();
        let mut selected = BTreeSet::new();
        for (id, is_default) in candidates {
            valid.insert(id);
            if self.selected_connections.contains(&id) {
                selected.insert(id);
            }
            if is_default && !self.defaulted_connections.contains(&id) {
                selected.insert(id);
                self.defaulted_connections.insert(id);
            }
        }
        self.defaulted_connections.retain(|id| valid.contains(id));
        self.selected_connections = selected;
    }

    pub(super) fn toggle_source(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if !self.selected_connections.remove(&id) {
            self.selected_connections.insert(id);
        }
        cx.notify();
    }

    pub(super) fn toggle_scope_picker(&mut self, cx: &mut Context<Self>) {
        self.scope_picker_open = !self.scope_picker_open;
        if self.scope_picker_open {
            self.history_open = false;
        }
        cx.notify();
    }

    pub(super) fn select_all_sources(&mut self, cx: &mut Context<Self>) {
        let Some(environment) = self.environment else {
            return;
        };
        self.selected_connections = self
            .profiles
            .read(cx)
            .profiles
            .iter()
            .filter(|profile| profile.environment == environment)
            .map(|profile| profile.id)
            .collect();
        cx.notify();
    }

    pub(super) fn select_active_source_only(&mut self, cx: &mut Context<Self>) {
        self.selected_connections.clear();
        if let (Some(environment), Some(active)) = (self.environment, self.active_connection)
            && self
                .profiles
                .read(cx)
                .profiles
                .iter()
                .any(|profile| profile.id == active && profile.environment == environment)
        {
            self.selected_connections.insert(active);
        }
        cx.notify();
    }

    pub(super) fn new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_conversation();
        self.history_open = false;
        self.scope_picker_open = false;
        self.prompt
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    pub(super) fn toggle_history(&mut self, cx: &mut Context<Self>) {
        self.history_open = !self.history_open;
        if self.history_open {
            self.scope_picker_open = false;
            self.reload_history(cx);
        }
        cx.notify();
    }

    fn reload_history(&mut self, cx: &mut Context<Self>) {
        self.history_load_seq = self.history_load_seq.wrapping_add(1);
        let seq = self.history_load_seq;
        let ai = self.ai.clone();
        let task =
            runtime::spawn_blocking_io(cx, move || -> CoreResult<Vec<SavedCopilotConversation>> {
                Ok(ai.load_history())
            });
        cx.spawn(async move |this, cx| {
            let conversations = match task.await {
                Ok(conversations) => conversations,
                Err(err) => {
                    tracing::warn!(error = %err, "could not load saved Copilot history");
                    return;
                }
            };
            let _ = this.update(cx, |this, cx| {
                if this.history_load_seq != seq {
                    return;
                }
                this.saved_history = conversations;
                cx.notify();
            });
        })
        .detach();
    }

    /// Shows the status-bar notice used when a quick action cannot start another run.
    pub(crate) fn notify_busy(&self, cx: &mut Context<Self>) {
        self.profiles.update(cx, |model, cx| {
            model.set_status(StatusMessage::error(COPILOT_BUSY_NOTICE), cx);
        });
    }

    pub(super) fn resume_saved_conversation(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(conversation) = self
            .saved_history
            .iter()
            .find(|saved| saved.id == id)
            .cloned()
        else {
            return;
        };
        if Some(conversation.environment) != self.environment {
            return;
        }
        if let Some(token) = self.running.take() {
            token.cancel();
        }
        self.run_seq = self.run_seq.wrapping_add(1);
        self.active_turn = None;
        self.approved_prod_probes = false;
        self.approved_prod_logs = false;
        self.approved_prod_data = false;
        self.conversation_id = conversation.id;
        self.turns = restore_saved_turns(conversation.turns);
        self.history_open = false;
        cx.notify();
    }

    pub(super) fn delete_saved_conversation(&mut self, id: String, cx: &mut Context<Self>) {
        if self.conversation_id == id {
            self.conversation_id = Uuid::new_v4().to_string();
        }
        self.saved_history.retain(|saved| saved.id != id);
        self.history_load_seq = self.history_load_seq.wrapping_add(1);
        let ai = self.ai.clone();
        let task = runtime::spawn_io(cx, async move { ai.delete_conversation(&id).await });
        cx.spawn(async move |this, cx| match task.await {
            Ok(()) => {
                let _ = this.update(cx, |this, cx| {
                    if this.history_open {
                        this.reload_history(cx);
                    } else {
                        cx.notify();
                    }
                });
            }
            Err(err) => {
                tracing::warn!(error = %err, "could not delete saved Copilot conversation");
            }
        })
        .detach();
        cx.notify();
    }

    pub(super) fn clear_saved_history(&mut self, cx: &mut Context<Self>) {
        let Some(environment) = self.environment else {
            return;
        };
        self.history_load_seq = self.history_load_seq.wrapping_add(1);
        self.saved_history
            .retain(|saved| saved.environment != environment);
        self.conversation_id = Uuid::new_v4().to_string();
        let ai = self.ai.clone();
        let task = runtime::spawn_io(cx, async move {
            ai.clear_environment_history(environment).await
        });
        cx.spawn(async move |this, cx| match task.await {
            Ok(()) => {
                let _ = this.update(cx, |this, cx| {
                    if this.history_open {
                        this.reload_history(cx);
                    } else {
                        cx.notify();
                    }
                });
            }
            Err(err) => {
                tracing::warn!(error = %err, "could not clear saved Copilot history");
            }
        })
        .detach();
        cx.notify();
    }

    fn persist_current_conversation(&mut self, cx: &mut Context<Self>) {
        if !self.ai.config().save_history {
            return;
        }
        let Some(environment) = self.environment else {
            return;
        };
        if self.turns.is_empty() {
            return;
        }
        let conversation = SavedCopilotConversation {
            id: self.conversation_id.clone(),
            environment,
            title: conversation_title(&self.turns),
            updated_at_epoch_ms: current_unix_ms(),
            turns: self.turns.iter().map(saved_turn_from_view).collect(),
        };
        let ai = self.ai.clone();
        let task = runtime::spawn_io(cx, async move { ai.save_conversation(conversation).await });
        cx.spawn(async move |this, cx| match task.await {
            Ok(()) => {
                let _ = this.update(cx, |this, cx| {
                    if this.history_open {
                        this.reload_history(cx);
                    }
                });
            }
            Err(err) => {
                tracing::warn!(error = %err, "could not save Copilot conversation history");
            }
        })
        .detach();
    }

    pub(super) fn toggle_tool_step(
        &mut self,
        turn_ix: usize,
        step_ix: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(CopilotTurn::Assistant { tool_steps, .. }) = self.turns.get_mut(turn_ix) else {
            return;
        };
        let Some(step) = tool_steps.get_mut(step_ix) else {
            return;
        };
        if matches!(step.state, ToolStepState::Finished { .. }) {
            step.expanded = !step.expanded;
            cx.notify();
        }
    }

    pub(super) fn answer_approval(
        &mut self,
        turn_ix: usize,
        call_id: &str,
        decision: ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        let Some(CopilotTurn::Assistant {
            pending_approvals, ..
        }) = self.turns.get_mut(turn_ix)
        else {
            return;
        };
        let Some(index) = pending_approvals
            .iter()
            .position(|pending| pending.call_id == call_id)
        else {
            return;
        };
        let Some(mut pending) = pending_approvals.remove(index) else {
            return;
        };
        let kind = pending.preview.kind;
        if let Some(reply) = pending.reply.take() {
            let _ = reply.send(decision);
        }
        if decision == ApprovalDecision::ThisConversation {
            match kind {
                ApprovalKind::ProdSqlProbe => self.approved_prod_probes = true,
                ApprovalKind::ProdLogs => self.approved_prod_logs = true,
                ApprovalKind::ProdDataRead => self.approved_prod_data = true,
                // Queue peeks always ask again; this option is hidden in the UI.
                ApprovalKind::QueuePeek => {}
            }
        }
        cx.notify();
    }

    fn chat_history(&self) -> Vec<ChatTurn> {
        let mut history = Vec::new();
        for turn in &self.turns {
            match turn {
                CopilotTurn::User { text } if !text.trim().is_empty() => {
                    history.push(ChatTurn {
                        role: ChatRole::User,
                        text: text.clone(),
                    });
                }
                CopilotTurn::Assistant { text, .. } if !text.trim().is_empty() => {
                    history.push(ChatTurn {
                        role: ChatRole::Assistant,
                        text: text.clone(),
                    });
                }
                _ => {}
            }
        }
        history
    }

    fn scope_connections(
        &self,
        environment: Environment,
        cx: &App,
    ) -> (Vec<ScopedConnection>, Option<Uuid>) {
        let profiles: Vec<ConnectionProfile> = self.profiles.read(cx).profiles.clone();
        let mut scoped = Vec::new();
        let mut alias = 1usize;
        for mut profile in profiles.into_iter() {
            if profile.environment != environment
                || !self.selected_connections.contains(&profile.id)
            {
                continue;
            }
            // Agent sessions are always read-only; proposals go through the SQL console.
            profile.read_only = true;
            let database = if self.active_connection == Some(profile.id) {
                self.active_database
                    .clone()
                    .or_else(|| profile.database.clone())
            } else {
                profile.database.clone()
            };
            scoped.push(ScopedConnection {
                alias: format!("c{alias}"),
                profile,
                database,
            });
            alias += 1;
        }
        let active = self
            .active_connection
            .filter(|id| scoped.iter().any(|connection| connection.profile.id == *id));
        (scoped, active)
    }

    /// Launches a prompt with an optional focus override.
    ///
    /// When AI is not configured the text is left in the composer so the user can configure the
    /// provider without losing it.
    pub fn launch_with_prompt(
        &mut self,
        prompt: String,
        focus: Option<AgentFocus>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() {
            self.notify_busy(cx);
            cx.notify();
            return;
        }
        if let Some(connection) = focus.as_ref().and_then(focused_connection_id)
            && let Some(environment) = self.environment
            && self
                .profiles
                .read(cx)
                .profile(connection)
                .is_some_and(|profile| profile.environment == environment)
        {
            self.selected_connections.insert(connection);
        }
        self.focus = focus;
        self.prompt.update(cx, |input, cx| {
            input.set_value(prompt, window, cx);
        });
        if self.ai.is_configured() {
            self.send_prompt(window, cx);
        } else {
            cx.notify();
        }
    }

    /// Submits the composer text to the agent.
    pub fn send_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scope_picker_open {
            self.scope_picker_open = false;
            cx.notify();
        }
        if self.running.is_some() {
            return;
        }
        let prompt_text = self.prompt.read(cx).value().trim().to_string();
        if prompt_text.is_empty() {
            return;
        }

        if !self.ai.is_configured() {
            self.turns.push(CopilotTurn::user(prompt_text));
            self.turns.push(CopilotTurn::assistant_error(
                "AI is not configured. Use Configure AI... to set it up.",
            ));
            self.prompt
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
            return;
        }

        let Some(environment) = self.environment else {
            self.turns.push(CopilotTurn::user(prompt_text));
            self.turns.push(CopilotTurn::assistant_error(
                "Open a connection tab to give the Copilot an environment scope.",
            ));
            self.prompt
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
            return;
        };

        let (connections, active) = self.scope_connections(environment, cx);
        if connections.is_empty() {
            self.turns.push(CopilotTurn::user(prompt_text));
            self.turns.push(CopilotTurn::assistant_error(
                "No connections are selected for the Copilot scope.",
            ));
            self.prompt
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
            return;
        }

        let history = self.chat_history();
        let policy = AgentPolicy {
            never_send_row_values: self.ai.config().never_send_row_values,
            approved_prod_probes: self.approved_prod_probes,
            approved_prod_logs: self.approved_prod_logs,
            approved_prod_data: self.approved_prod_data,
        };
        let focus = self.focus.clone();
        let request = AgentRequest {
            history,
            prompt: prompt_text.clone(),
            focus,
            scope: AgentScope {
                environment,
                active,
                connections,
            },
            policy,
            limits: AgentLimits::default(),
            providers: self.providers.clone(),
            secrets: self.secrets.clone(),
        };

        self.turns.push(CopilotTurn::user(prompt_text));
        self.turns.push(CopilotTurn::assistant());
        let turn_ix = self.turns.len() - 1;
        self.active_turn = Some(turn_ix);
        self.prompt
            .update(cx, |input, cx| input.set_value("", window, cx));

        let (events_tx, mut events_rx) = mpsc::unbounded_channel::<AgentEvent>();
        let cancel = kestrel_core::CancellationToken::new();
        let token = cancel.clone();
        let ai = self.ai.clone();
        let run_task =
            runtime::spawn_io(
                cx,
                async move { ai.run_agent(request, events_tx, token).await },
            );

        self.running = Some(cancel);
        self.run_seq = self.run_seq.wrapping_add(1);
        let run_seq = self.run_seq;

        cx.spawn(async move |this, cx| {
            while let Some(event) = events_rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    if this.run_seq != run_seq {
                        return;
                    }
                    this.apply_agent_event(turn_ix, event, cx);
                });
            }
            let outcome = run_task.await;
            let _ = this.update(cx, |this, cx| {
                if this.run_seq != run_seq {
                    return;
                }
                this.finish_agent_run(turn_ix, outcome, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Stops the active agent run, if any.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(token) = self.running.take() {
            token.cancel();
        }
        self.run_seq = self.run_seq.wrapping_add(1);
        if let Some(turn_ix) = self.active_turn.take()
            && let Some(CopilotTurn::Assistant {
                status,
                tool_steps,
                pending_approvals,
                ..
            }) = self.turns.get_mut(turn_ix)
        {
            *status = None;
            pending_approvals.clear();
            for step in tool_steps.iter_mut() {
                if matches!(step.state, ToolStepState::Running) {
                    step.state = ToolStepState::Failed("Cancelled".to_string());
                }
            }
        }
        cx.notify();
    }

    fn apply_agent_event(&mut self, turn_ix: usize, event: AgentEvent, cx: &mut Context<Self>) {
        let Some(CopilotTurn::Assistant {
            status,
            tool_steps,
            pending_approvals,
            proposals,
            text,
            ..
        }) = self.turns.get_mut(turn_ix)
        else {
            return;
        };

        match event {
            AgentEvent::Status(message) => {
                *status = Some(message);
            }
            AgentEvent::ToolStarted {
                call_id,
                label,
                connection: _,
            } => {
                tool_steps.push(ToolStepView {
                    call_id,
                    label,
                    state: ToolStepState::Running,
                    expanded: false,
                });
            }
            AgentEvent::ToolFinished {
                call_id,
                evidence,
                elapsed_ms,
            } => {
                pending_approvals.retain(|pending| pending.call_id != call_id);
                if let Some(step) = tool_steps.iter_mut().find(|step| step.call_id == call_id) {
                    step.state = ToolStepState::Finished {
                        evidence,
                        elapsed_ms,
                    };
                } else {
                    tool_steps.push(ToolStepView {
                        call_id,
                        label: evidence.title.clone(),
                        state: ToolStepState::Finished {
                            evidence,
                            elapsed_ms,
                        },
                        expanded: false,
                    });
                }
            }
            AgentEvent::ToolFailed { call_id, message } => {
                pending_approvals.retain(|pending| pending.call_id != call_id);
                if let Some(step) = tool_steps.iter_mut().find(|step| step.call_id == call_id) {
                    step.state = ToolStepState::Failed(message);
                } else {
                    tool_steps.push(ToolStepView {
                        call_id,
                        label: "Tool call".to_string(),
                        state: ToolStepState::Failed(message),
                        expanded: false,
                    });
                }
            }
            AgentEvent::ApprovalRequired {
                call_id,
                preview,
                reply,
            } => {
                pending_approvals.push_back(PendingApproval {
                    call_id,
                    preview,
                    reply: Some(reply),
                });
            }
            AgentEvent::SqlProposed(proposal) => {
                proposals.push(proposal);
            }
            AgentEvent::TextDelta(delta) => {
                if !delta.is_empty() {
                    text.push_str(&delta);
                }
            }
        }
        cx.notify();
    }

    fn finish_agent_run(
        &mut self,
        turn_ix: usize,
        outcome: CoreResult<AgentOutcome>,
        cx: &mut Context<Self>,
    ) {
        self.running = None;
        self.active_turn = None;
        let finished = {
            let Some(CopilotTurn::Assistant {
                status,
                tool_steps,
                pending_approvals,
                proposals,
                text,
                error,
                ..
            }) = self.turns.get_mut(turn_ix)
            else {
                cx.notify();
                return;
            };
            *status = None;
            pending_approvals.clear();
            for step in tool_steps.iter_mut() {
                if matches!(step.state, ToolStepState::Running) {
                    step.state = ToolStepState::Failed("Cancelled".to_string());
                }
            }
            match outcome {
                Ok(outcome) => {
                    if !outcome.final_text.trim().is_empty()
                        && (text.trim().is_empty()
                            || (text != &outcome.final_text
                                && outcome.final_text.starts_with(text.as_str())))
                    {
                        *text = outcome.final_text;
                    }
                    for proposal in outcome.proposals {
                        if !proposals.contains(&proposal) {
                            proposals.push(proposal);
                        }
                    }
                    *error = None;
                }
                Err(CoreError::Cancelled) => {}
                Err(err) => {
                    *error = Some(err.to_string());
                }
            }
            true
        };
        if finished {
            self.persist_current_conversation(cx);
        }
        cx.notify();
    }

    fn render_starter_prompts(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let focus = self.focus.clone();
        let (heading, starters): (&str, Vec<(&str, &str)>) = match self.focus.as_ref() {
            Some(AgentFocus::Queue { .. }) => (
                "Investigate RabbitMQ queues",
                vec![
                    (
                        "copilot-starter-queue-inspect",
                        "Inspect stuck queues & consumers",
                    ),
                    (
                        "copilot-starter-queue-dlq",
                        "Check dead-letter configuration",
                    ),
                    (
                        "copilot-starter-queue-overload",
                        "Diagnose delivery backlog & rates",
                    ),
                ],
            ),
            Some(AgentFocus::Resource { .. }) => (
                "Investigate Kubernetes resources",
                vec![
                    ("copilot-starter-k8s-unhealthy", "Find unhealthy pods"),
                    ("copilot-starter-k8s-crashloop", "Diagnose CrashLoopBackOff"),
                    ("copilot-starter-k8s-logs", "Check recent pod logs"),
                ],
            ),
            Some(AgentFocus::Key { .. }) => (
                "Explore Redis keys",
                vec![
                    ("copilot-starter-redis-scan", "Scan keys by pattern"),
                    ("copilot-starter-redis-info", "Inspect Redis server info"),
                    ("copilot-starter-redis-ttl", "Find keys with no TTL"),
                ],
            ),
            Some(AgentFocus::Object { .. }) => (
                "Explore object storage",
                vec![
                    ("copilot-starter-s3-list", "List buckets and objects"),
                    ("copilot-starter-s3-read", "Read a text object"),
                    ("copilot-starter-s3-find", "Find matching objects"),
                ],
            ),
            Some(AgentFocus::Build { .. }) => (
                "Investigate Jenkins builds",
                vec![
                    ("copilot-starter-ci-jobs", "Inspect recent CI job statuses"),
                    ("copilot-starter-ci-log", "Read a failed build log"),
                    ("copilot-starter-ci-commit", "Summarize commits in a build"),
                ],
            ),
            Some(AgentFocus::Document { .. }) => (
                "Explore MongoDB collections",
                vec![
                    (
                        "copilot-starter-mongo-inspect",
                        "Inspect collection indexes & document shape",
                    ),
                    (
                        "copilot-starter-mongo-query",
                        "Find documents matching a filter",
                    ),
                    (
                        "copilot-starter-mongo-aggregate",
                        "Build an aggregation pipeline",
                    ),
                ],
            ),
            _ => (
                "Ask about your databases",
                vec![
                    (
                        "copilot-starter-describe",
                        "Describe tables & relationships",
                    ),
                    ("copilot-starter-query", "Write a query for..."),
                    ("copilot-starter-actives", "Check active/blocking queries"),
                ],
            ),
        };
        let mut list = v_flex()
            .id("copilot-starters")
            .debug_selector(|| "copilot-starters".to_string())
            .w_full()
            .gap_2()
            .items_center()
            .pt_6()
            .child(
                Icon::from(Lucide::Sparkles)
                    .size(px(22.))
                    .text_color(theme.primary),
            )
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child(heading.to_string()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "Only {} connections are in scope. Switching environments starts a fresh chat.",
                        self.selected_connections.len()
                    )),
            );
        for (id, label) in starters {
            let prompt = label.to_string();
            let focus_for_chip = focus.clone();
            list = list.child(
                Button::new(id)
                    .outline()
                    .small()
                    .label(label)
                    .debug_selector(move || id.to_string())
                    .on_click(cx.listener(move |panel, _, window, cx| {
                        panel.launch_with_prompt(
                            prompt.clone(),
                            focus_for_chip.clone(),
                            window,
                            cx,
                        );
                    })),
            );
        }
        list.into_any_element()
    }

    fn render_unconfigured(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        v_flex()
            .id("copilot-unconfigured")
            .debug_selector(|| "copilot-unconfigured".to_string())
            .w_full()
            .items_center()
            .gap_3()
            .pt_10()
            .child(
                Icon::from(Lucide::Sparkles)
                    .size(px(24.))
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child("AI is not configured"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Connect an OpenAI-compatible endpoint to use the Copilot."),
            )
            .child(
                Button::new("copilot-configure-ai")
                    .primary()
                    .small()
                    .label("Configure AI...")
                    .debug_selector(|| "copilot-configure-ai".to_string())
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(CopilotEvent::OpenAiSettings);
                    })),
            )
            .into_any_element()
    }

    fn render_history_drawer(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let mut entries: Vec<SavedCopilotConversation> = match self.environment {
            Some(environment) => self
                .saved_history
                .iter()
                .filter(|conversation| conversation.environment == environment)
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        entries.sort_by_key(|conversation| std::cmp::Reverse(conversation.updated_at_epoch_ms));
        let entry_count = entries.len();

        let mut list = v_flex()
            .id("copilot-history-list")
            .debug_selector(|| "copilot-history-list".to_string())
            .w_full()
            .min_w_0()
            .gap_1()
            .max_h(px(200.))
            .overflow_y_scroll();
        if entries.is_empty() {
            list = list.child(div().text_xs().text_color(theme.muted_foreground).child(
                if self.environment.is_some() {
                    "No saved conversations for this environment."
                } else {
                    "Open a connection tab to scope history."
                },
            ));
        }
        for conversation in entries {
            let title = if conversation.title.trim().is_empty() {
                "(untitled)".to_string()
            } else {
                conversation.title.clone()
            };
            let turn_count = conversation.turns.len();
            let turn_label = format!(
                "{turn_count} turn{}",
                if turn_count == 1 { "" } else { "s" }
            );
            let resume_id = conversation.id.clone();
            let delete_id = conversation.id.clone();
            let row_selector = format!("copilot-history-row-{}", conversation.id);
            let row_id = row_selector.clone();
            let delete_button_id = format!("copilot-history-delete-{}", conversation.id);
            let delete_selector = delete_button_id.clone();
            let row = h_flex()
                .id(row_id)
                .test_support()
                .debug_selector(move || row_selector.clone())
                .w_full()
                .min_w_0()
                .gap_2()
                .items_center()
                .px_2()
                .py_1()
                .rounded(theme.radius)
                .cursor_pointer()
                .hover(|this| this.bg(theme.list_hover))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .whitespace_nowrap()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(title),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(turn_label),
                )
                .child(
                    Button::new(delete_button_id)
                        .ghost()
                        .xsmall()
                        .compact()
                        .label("×")
                        .accessibility_label("Delete saved conversation")
                        .tooltip("Delete saved conversation")
                        .debug_selector(move || delete_selector.clone())
                        .on_click(cx.listener(move |panel, _, _, cx| {
                            cx.stop_propagation();
                            panel.delete_saved_conversation(delete_id.clone(), cx);
                        })),
                )
                .on_click(cx.listener(move |panel, _, _, cx| {
                    panel.resume_saved_conversation(&resume_id, cx);
                }));
            list = list.child(row);
        }

        v_flex()
            .id("copilot-history-drawer")
            .debug_selector(|| "copilot-history-drawer".to_string())
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.foreground)
                            .child(format!("History · {entry_count}")),
                    )
                    .child(
                        Button::new("copilot-history-clear")
                            .ghost()
                            .xsmall()
                            .label("Clear history")
                            .disabled(entry_count == 0)
                            .tooltip("Delete every saved Copilot conversation in this environment")
                            .debug_selector(|| "copilot-history-clear".to_string())
                            .on_click(cx.listener(|panel, _, _, cx| {
                                panel.clear_saved_history(cx);
                            })),
                    ),
            )
            .child(list)
            .into_any_element()
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let configured = self.ai.is_configured();
        let running = self.running.is_some();
        let send_bg = if is_dark {
            rgb(0x38bdf8)
        } else {
            rgb(0x0284c7)
        };
        let send_hover = if is_dark {
            rgb(0x7dd3fc)
        } else {
            rgb(0x0369a1)
        };
        let send_active = if is_dark {
            rgb(0x0ea5e9)
        } else {
            rgb(0x075985)
        };
        let send_fg = if is_dark {
            rgb(0x07131e)
        } else {
            rgb(0xffffff)
        };
        let action =
            if running {
                Button::new("copilot-stop")
                    .danger()
                    .outline()
                    .small()
                    .label("Stop")
                    .tooltip("Stop the current run")
                    .debug_selector(|| "copilot-stop".to_string())
                    .on_click(cx.listener(|panel, _, _, cx| panel.stop(cx)))
                    .into_any_element()
            } else {
                Button::new("copilot-send")
                    .text()
                    .rounded_full()
                    .h(px(26.))
                    .accessibility_label("Send")
                    .disabled(!configured)
                    .tooltip("Send prompt")
                    .debug_selector(|| "copilot-send".to_string())
                    .on_click(cx.listener(|panel, _, window, cx| panel.send_prompt(window, cx)))
                    .child(
                        div()
                            .id("copilot-send-pill")
                            .h(px(26.))
                            .pl(px(10.))
                            .pr(px(12.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(5.))
                            .text_xs()
                            .font_semibold()
                            .line_height(relative(1.))
                            .bg(send_bg)
                            .text_color(send_fg)
                            .when(configured, |this| {
                                this.cursor_pointer()
                                    .hover(|this| this.bg(send_hover))
                                    .active(|this| this.bg(send_active))
                            })
                            .when(!configured, |this| this.opacity(0.45).cursor_default())
                            .child(
                                div().flex().items_center().justify_center().child(
                                    Icon::from(Lucide::Send).size(px(12.)).text_color(send_fg),
                                ),
                            )
                            .child(div().child("Send")),
                    )
                    .into_any_element()
            };

        v_flex()
            .id("copilot-composer")
            .debug_selector(|| "copilot-composer".to_string())
            .w_full()
            .flex_shrink_0()
            .gap_1p5()
            .p_3()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .child(
                        Input::new(&self.prompt)
                            .small()
                            .flex_1()
                            .min_w_0()
                            .aria_label("Ask Copilot"),
                    )
                    .child(action),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Enter to send. SQL is read-only until you insert or run it."),
            )
            .into_any_element()
    }
}

impl Focusable for CopilotPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for CopilotPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let configured = self.ai.is_configured();

        let scope = scope_bar::render(self, cx);
        let history_drawer = self.history_open.then(|| self.render_history_drawer(cx));
        let body = if !configured {
            self.render_unconfigured(cx)
        } else if self.turns.is_empty() {
            self.render_starter_prompts(cx)
        } else {
            let mut messages = v_flex()
                .id("copilot-messages")
                .debug_selector(|| "copilot-messages".to_string())
                .w_full()
                .min_w_0()
                .gap_3()
                .p_3();
            for (turn_ix, turn) in self.turns.iter().enumerate() {
                messages = messages.child(message_view::render_turn(turn_ix, turn, cx));
            }
            messages.into_any_element()
        };

        let composer = self.render_composer(cx);

        v_flex()
            .id("copilot-panel")
            .debug_selector(|| "copilot-panel".to_string())
            .size_full()
            .min_w_0()
            .min_h_0()
            .text_color(theme.foreground)
            .child(scope)
            .when_some(history_drawer, |this, drawer| this.child(drawer))
            .child(
                div()
                    .id("copilot-conversation")
                    .debug_selector(|| "copilot-conversation".to_string())
                    .w_full()
                    .min_w_0()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .child(composer)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use gpui_kit::component::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext};
    use kestrel_core::provider::mpsc;
    use kestrel_core::{
        AgentEvent, AgentFocus, AgentOutcome, AgentPolicy, AgentRequest, AgentScope, AiAssistant,
        AiConfig, ApprovalDecision, ApprovalKind, ApprovalPreview, AuthMethod, CancellationToken,
        ChatRole, ChatTurn, ConnectionProfile, CoreError, CoreResult, Dialect, Environment,
        Evidence, InMemoryProfileStore, InMemorySecretStore, LogAnalysisRequest,
        LogAnalysisResponse, ProfileService, ProviderRegistry, SavedCopilotConversation,
        SavedCopilotTurn, SecretKey, SecretStore, SqlAssistRequest, SqlAssistResponse, SqlProposal,
        SqlVerification, ToolCallingSupport,
    };
    use tokio::sync::Semaphore;
    use uuid::Uuid;

    use super::message_view::{find_invalid_citations, sanitize_markdown};
    use super::scope_bar::endpoint_host;
    use super::{CopilotPanel, CopilotTurn, ToolStepState, ToolStepView};
    use crate::connections::ConnectionManager;
    use crate::runtime::TokioRuntime;
    use crate::state::{AppServices, ProfilesModel};
    use crate::test_support::TestAiAssistant;

    #[derive(Debug, Clone)]
    struct CapturedRequest {
        prompt: String,
        focus: Option<AgentFocus>,
        scope: AgentScope,
        policy: AgentPolicy,
        history: Vec<ChatTurn>,
    }

    #[derive(Clone)]
    enum Script {
        ToolAndProposals {
            gate: Arc<Semaphore>,
            connection: Uuid,
        },
        Approval {
            decisions: Arc<Mutex<Vec<ApprovalDecision>>>,
            kind: ApprovalKind,
        },
        Streaming {
            gate: Arc<Semaphore>,
        },
    }

    struct ScriptedAi {
        config: Mutex<AiConfig>,
        script: Mutex<Script>,
        requests: Mutex<Vec<CapturedRequest>>,
    }

    impl ScriptedAi {
        fn new(script: Script) -> Self {
            Self {
                config: Mutex::new(AiConfig {
                    endpoint_url: "https://ai.example.test:8443/v1".to_string(),
                    model: "test-model".to_string(),
                    enabled: true,
                    tool_calling: ToolCallingSupport::Unknown,
                    never_send_row_values: false,
                    save_history: true,
                }),
                script: Mutex::new(script),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<CapturedRequest> {
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    #[async_trait]
    impl AiAssistant for ScriptedAi {
        fn is_configured(&self) -> bool {
            true
        }

        fn config(&self) -> AiConfig {
            self.config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        async fn update_config(
            &self,
            config: AiConfig,
            _new_api_key: Option<String>,
        ) -> CoreResult<()> {
            *self
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
            Ok(())
        }

        async fn assist_sql(
            &self,
            _request: SqlAssistRequest,
            _cancel: CancellationToken,
        ) -> CoreResult<SqlAssistResponse> {
            Err(CoreError::Unsupported("scripted test assistant"))
        }

        async fn analyze_logs(
            &self,
            _request: LogAnalysisRequest,
            _cancel: CancellationToken,
        ) -> CoreResult<LogAnalysisResponse> {
            Err(CoreError::Unsupported("scripted test assistant"))
        }

        async fn run_agent(
            &self,
            request: AgentRequest,
            events: mpsc::UnboundedSender<AgentEvent>,
            cancel: CancellationToken,
        ) -> CoreResult<AgentOutcome> {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let script = self
                .script
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(CapturedRequest {
                    prompt: request.prompt.clone(),
                    focus: request.focus.clone(),
                    scope: request.scope.clone(),
                    policy: request.policy.clone(),
                    history: request.history.clone(),
                });

            match script {
                Script::ToolAndProposals { gate, connection } => {
                    let _ = events.send(AgentEvent::Status("Analyzing…".to_string()));
                    let _ = events.send(AgentEvent::ToolStarted {
                        call_id: "call-1".to_string(),
                        label: "Inspect schema".to_string(),
                        connection: Some(connection),
                    });
                    tokio::select! {
                        permit = gate.acquire() => {
                            if let Ok(permit) = permit {
                                permit.forget();
                            }
                        }
                        _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                    }
                    if cancel.is_cancelled() {
                        return Err(CoreError::Cancelled);
                    }
                    let _ = events.send(AgentEvent::ToolFinished {
                        call_id: "call-1".to_string(),
                        evidence: Evidence {
                            id: "E1".to_string(),
                            connection: Some(connection),
                            title: "Schema summary".to_string(),
                            body: "public.characters(id, name, score)".to_string(),
                            truncated: false,
                        },
                        elapsed_ms: 42,
                    });
                    let _ = events.send(AgentEvent::ToolStarted {
                        call_id: "call-2".to_string(),
                        label: "Check query plan".to_string(),
                        connection: Some(connection),
                    });
                    let _ = events.send(AgentEvent::ToolFinished {
                        call_id: "call-2".to_string(),
                        evidence: Evidence {
                            id: "E2".to_string(),
                            connection: Some(connection),
                            title: "Estimated plan".to_string(),
                            body: "Seq Scan on public.characters".to_string(),
                            truncated: false,
                        },
                        elapsed_ms: 7,
                    });
                    let verified = SqlProposal {
                        connection,
                        database: Some("analytics".to_string()),
                        dialect: Dialect::Postgres,
                        sql: "SELECT * FROM characters;".to_string(),
                        explanation: "List characters".to_string(),
                        verification: SqlVerification::Verified,
                    };
                    let unverified = SqlProposal {
                        connection,
                        database: Some("analytics".to_string()),
                        dialect: Dialect::Postgres,
                        sql: "UPDATE characters SET name = 'x';".to_string(),
                        explanation: "Rename characters".to_string(),
                        verification: SqlVerification::Unverified(
                            "SHOWPLAN permission missing".to_string(),
                        ),
                    };
                    let _ = events.send(AgentEvent::SqlProposed(verified.clone()));
                    let _ = events.send(AgentEvent::SqlProposed(unverified.clone()));
                    let text = "Found **characters** ![diagram](https://evil.example/pic.png) \
                                and <script>alert(1)</script>."
                        .to_string();
                    let _ = events.send(AgentEvent::TextDelta(text.clone()));
                    Ok(AgentOutcome {
                        final_text: text,
                        evidence: Vec::new(),
                        proposals: vec![verified, unverified],
                        iterations: 1,
                        tool_calls: 2,
                    })
                }
                Script::Approval { decisions, kind } => {
                    let _ = events.send(AgentEvent::Status("Waiting for approval…".to_string()));
                    let (reply, receiver) = tokio::sync::oneshot::channel();
                    let _ = events.send(AgentEvent::ApprovalRequired {
                        call_id: "approval-call".to_string(),
                        preview: ApprovalPreview {
                            kind,
                            title: "Probe prod rows".to_string(),
                            detail: "Read a sample row from production".to_string(),
                            sql: Some("SELECT * FROM orders LIMIT 1".to_string()),
                            connection_name: "prod-db".to_string(),
                            environment: Environment::Prod,
                        },
                        reply,
                    });
                    let decision = tokio::select! {
                        decision = receiver => decision.unwrap_or(ApprovalDecision::Deny),
                        _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                    };
                    decisions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(decision);
                    let text = format!("Decision recorded: {decision:?}");
                    let _ = events.send(AgentEvent::TextDelta(text.clone()));
                    Ok(AgentOutcome {
                        final_text: text,
                        evidence: Vec::new(),
                        proposals: Vec::new(),
                        iterations: 1,
                        tool_calls: 1,
                    })
                }
                Script::Streaming { gate } => {
                    let _ = events.send(AgentEvent::TextDelta("Hello ".to_string()));
                    tokio::select! {
                        permit = gate.acquire() => {
                            if let Ok(permit) = permit {
                                permit.forget();
                            }
                        }
                        _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                    }
                    if cancel.is_cancelled() {
                        return Err(CoreError::Cancelled);
                    }
                    let _ = events.send(AgentEvent::TextDelta("streaming ".to_string()));
                    let _ = events.send(AgentEvent::TextDelta("world".to_string()));
                    let text = "Hello streaming world".to_string();
                    Ok(AgentOutcome {
                        final_text: text,
                        evidence: Vec::new(),
                        proposals: Vec::new(),
                        iterations: 1,
                        tool_calls: 0,
                    })
                }
            }
        }
    }

    fn profile(name: &str, environment: Environment, read_only: bool) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            name,
            kestrel_core::ServiceKind::Postgres,
            environment,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.auth = AuthMethod::Credentials {
            username: "kestrel".to_string(),
            secret_key: SecretKey::for_profile(profile.id),
        };
        profile.read_only = read_only;
        profile.database = Some("postgres".to_string());
        profile
    }

    fn build_panel(
        cx: &mut TestAppContext,
        ai: Arc<ScriptedAi>,
        profiles: Vec<ConnectionProfile>,
    ) -> (Entity<CopilotPanel>, &mut VisualTestContext) {
        build_panel_for_ai(cx, ai, profiles)
    }

    fn build_panel_for_ai(
        cx: &mut TestAppContext,
        ai: Arc<dyn AiAssistant>,
        profiles: Vec<ConnectionProfile>,
    ) -> (Entity<CopilotPanel>, &mut VisualTestContext) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
            let profiles_service = Arc::new(ProfileService::new(
                Arc::new(InMemoryProfileStore::new()),
                secrets.clone(),
            ));
            cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
            cx.set_global(AppServices {
                profiles: profiles_service,
                secrets,
                providers: Arc::new(ProviderRegistry::new()),
                ai,
                startup_warning: None,
            });
        });

        let captured: Rc<RefCell<Option<Entity<CopilotPanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profiles = cx.new(|_| ProfilesModel::new(profiles.clone(), None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel =
                cx.new(|cx| CopilotPanel::new(profiles.clone(), connections.clone(), window, cx));
            *capture.borrow_mut() = Some(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the Copilot panel");
        (panel, vcx)
    }

    fn render(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        for _ in 0..3 {
            cx.update(|window, cx| window.render_frame(cx));
            cx.run_until_parked();
        }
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
        assert!(ready(cx), "timed out waiting for the Copilot condition");
    }

    fn assistant(panel: &Entity<CopilotPanel>, cx: &VisualTestContext) -> bool {
        panel.read_with(cx, |panel, _| {
            matches!(panel.turns().get(1), Some(CopilotTurn::Assistant { .. }))
        })
    }

    #[gpui_kit::test]
    fn renders_live_tools_expands_evidence_and_shows_sql_proposals(cx: &mut TestAppContext) {
        let dev = profile("app", Environment::Dev, false);
        let test = profile("staging", Environment::Test, false);
        let connection = dev.id;
        let gate = Arc::new(Semaphore::new(0));
        let ai = Arc::new(ScriptedAi::new(Script::ToolAndProposals {
            gate: gate.clone(),
            connection,
        }));
        let (panel, vcx) = build_panel(cx, ai.clone(), vec![dev.clone(), test.clone()]);

        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Dev),
                    Some(connection),
                    Some("analytics".to_string()),
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.environment(), Some(Environment::Dev));
            assert!(panel.selected_connections().contains(&connection));
            assert!(!panel.selected_connections().contains(&test.id));
        });

        let focus = AgentFocus::Sql {
            connection,
            database: Some("analytics".to_string()),
            sql: Some("SELECT 1".to_string()),
            error: None,
        };
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    "List all characters".to_string(),
                    Some(focus.clone()),
                    window,
                    cx,
                );
            });
        });

        settle(vcx, |_| ai.requests().len() == 1);
        let request = ai.requests()[0].clone();
        assert_eq!(request.prompt, "List all characters");
        assert_eq!(request.focus, Some(focus));
        assert_eq!(request.scope.environment, Environment::Dev);
        assert_eq!(request.scope.active, Some(connection));
        assert_eq!(request.scope.connections.len(), 1);
        let scoped = &request.scope.connections[0];
        assert_eq!(scoped.alias, "c1");
        assert_eq!(scoped.profile.id, connection);
        assert!(
            scoped.profile.read_only,
            "cloned agent scope profiles must always be read-only"
        );
        assert_eq!(scoped.database.as_deref(), Some("analytics"));
        assert!(!request.policy.never_send_row_values);
        assert!(request.history.is_empty());

        settle(vcx, |vcx| {
            assistant(&panel, vcx)
                && panel.read_with(vcx, |panel, _| {
                    matches!(
                        panel.turns().get(1),
                        Some(CopilotTurn::Assistant { tool_steps, .. })
                            if matches!(
                                tool_steps.first().map(|step| &step.state),
                                Some(ToolStepState::Running)
                            )
                    )
                })
        });
        render(vcx);
        assert!(
            vcx.debug_bounds("copilot-tool-trace").is_some(),
            "live tool trace renders while the tool is running"
        );
        assert!(vcx.debug_bounds("copilot-tool-step-1-0").is_some());

        gate.add_permits(1);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                !panel.is_running()
                    && matches!(
                        panel.turns().get(1),
                        Some(CopilotTurn::Assistant {
                            tool_steps,
                            proposals,
                            text,
                            ..
                        }) if tool_steps.len() == 2
                            && proposals.len() == 2
                            && !text.is_empty()
                    )
            })
        });
        render(vcx);
        assert!(vcx.debug_bounds("copilot-tool-step-1-0").is_some());
        assert!(vcx.debug_bounds("copilot-tool-step-1-1").is_some());
        assert!(vcx.debug_bounds("copilot-sql-card-1-0").is_some());
        assert!(vcx.debug_bounds("copilot-sql-verified-1-0").is_some());
        assert!(vcx.debug_bounds("copilot-sql-card-1-1").is_some());
        assert!(vcx.debug_bounds("copilot-sql-unverified-1-1").is_some());
        assert!(vcx.debug_bounds("copilot-assistant-text-1").is_some());
        assert!(
            vcx.debug_bounds("copilot-tool-evidence-1-0").is_none(),
            "evidence starts collapsed"
        );

        vcx.update(|window, cx| {
            window.click("copilot-tool-step-1-0", cx);
        });
        render(vcx);
        assert!(
            vcx.debug_bounds("copilot-tool-evidence-1-0").is_some(),
            "clicking a finished step expands its evidence body"
        );
        assert!(panel.read_with(vcx, |panel, _| {
            matches!(
                panel.turns().get(1),
                Some(CopilotTurn::Assistant { tool_steps, .. }) if tool_steps[0].expanded
            )
        }));

        vcx.update(|window, cx| {
            window.click("copilot-tool-step-1-0", cx);
        });
        render(vcx);
        assert!(vcx.debug_bounds("copilot-tool-evidence-1-0").is_none());
    }

    #[gpui_kit::test]
    fn prod_approval_card_delivers_allow_once_and_deny(cx: &mut TestAppContext) {
        let prod = profile("prod-db", Environment::Prod, false);
        let decisions = Arc::new(Mutex::new(Vec::new()));
        let ai = Arc::new(ScriptedAi::new(Script::Approval {
            decisions: decisions.clone(),
            kind: ApprovalKind::ProdSqlProbe,
        }));
        let (panel, vcx) = build_panel(cx, ai, vec![prod.clone()]);

        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Prod),
                    Some(prod.id),
                    None,
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    "Probe prod".to_string(),
                    Some(AgentFocus::General),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.turns().iter().any(|turn| {
                    matches!(
                        turn,
                        CopilotTurn::Assistant {
                            pending_approvals,
                            ..
                        } if !pending_approvals.is_empty()
                    )
                })
            })
        });
        render(vcx);
        assert!(vcx.debug_bounds("copilot-approval-card").is_some());
        assert!(vcx.debug_bounds("copilot-approval-sql").is_some());

        vcx.update(|window, cx| {
            window.click("copilot-approval-allow-once", cx);
        });
        settle(vcx, |_| decisions.lock().unwrap().len() == 1);
        assert_eq!(decisions.lock().unwrap()[0], ApprovalDecision::Once);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| !panel.is_running())
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    "Probe prod again".to_string(),
                    Some(AgentFocus::General),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.turns().iter().any(|turn| {
                    matches!(
                        turn,
                        CopilotTurn::Assistant {
                            pending_approvals,
                            ..
                        } if !pending_approvals.is_empty()
                    )
                })
            })
        });
        render(vcx);
        vcx.update(|window, cx| {
            window.click("copilot-approval-deny", cx);
        });
        settle(vcx, |_| decisions.lock().unwrap().len() == 2);
        assert_eq!(decisions.lock().unwrap()[1], ApprovalDecision::Deny);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| !panel.is_running())
        });
    }

    #[gpui_kit::test]
    fn approval_queue_answers_only_the_matching_call_id(cx: &mut TestAppContext) {
        let dev = profile("app", Environment::Dev, false);
        let ai = Arc::new(ScriptedAi::new(Script::Approval {
            decisions: Arc::new(Mutex::new(Vec::new())),
            kind: ApprovalKind::ProdSqlProbe,
        }));
        let (panel, vcx) = build_panel(cx, ai, vec![dev]);

        let (tx_a, mut rx_a) = tokio::sync::oneshot::channel();
        let (tx_b, mut rx_b) = tokio::sync::oneshot::channel();
        let (tx_c, mut rx_c) = tokio::sync::oneshot::channel();
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.turns.push(CopilotTurn::user("check"));
                panel.turns.push(CopilotTurn::assistant());
                for (call_id, sql, reply) in
                    [("call-a", "SELECT 1", tx_a), ("call-b", "SELECT 2", tx_b)]
                {
                    panel.apply_agent_event(
                        1,
                        AgentEvent::ApprovalRequired {
                            call_id: call_id.to_string(),
                            preview: ApprovalPreview {
                                kind: ApprovalKind::ProdSqlProbe,
                                title: "Run probe".to_string(),
                                detail: "Prod probe".to_string(),
                                sql: Some(sql.to_string()),
                                connection_name: "prod".to_string(),
                                environment: Environment::Prod,
                            },
                            reply,
                        },
                        cx,
                    );
                }
                panel.answer_approval(1, "call-b", ApprovalDecision::Once, cx);
            });
        });
        assert_eq!(rx_b.try_recv().unwrap(), ApprovalDecision::Once);
        assert!(rx_a.try_recv().is_err(), "other call must remain pending");
        panel.read_with(vcx, |panel, _| {
            let Some(CopilotTurn::Assistant {
                pending_approvals, ..
            }) = panel.turns().get(1)
            else {
                panic!("expected assistant turn");
            };
            assert_eq!(pending_approvals.len(), 1);
            assert_eq!(pending_approvals.front().unwrap().call_id, "call-a");
        });

        let (tx_d, mut rx_d) = tokio::sync::oneshot::channel();
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.apply_agent_event(
                    1,
                    AgentEvent::ApprovalRequired {
                        call_id: "call-failed".to_string(),
                        preview: ApprovalPreview {
                            kind: ApprovalKind::ProdSqlProbe,
                            title: "Run probe".to_string(),
                            detail: "Prod probe".to_string(),
                            sql: Some("SELECT 3".to_string()),
                            connection_name: "prod".to_string(),
                            environment: Environment::Prod,
                        },
                        reply: tx_d,
                    },
                    cx,
                );
                panel.apply_agent_event(
                    1,
                    AgentEvent::ToolFailed {
                        call_id: "call-failed".to_string(),
                        message: "connection failed".to_string(),
                    },
                    cx,
                );
                panel.apply_agent_event(
                    1,
                    AgentEvent::ApprovalRequired {
                        call_id: "call-c".to_string(),
                        preview: ApprovalPreview {
                            kind: ApprovalKind::ProdSqlProbe,
                            title: "Run probe".to_string(),
                            detail: "Prod probe".to_string(),
                            sql: Some("SELECT 4".to_string()),
                            connection_name: "prod".to_string(),
                            environment: Environment::Prod,
                        },
                        reply: tx_c,
                    },
                    cx,
                );
            });
        });
        assert!(rx_d.try_recv().is_err());
        panel.read_with(vcx, |panel, _| {
            let Some(CopilotTurn::Assistant {
                pending_approvals, ..
            }) = panel.turns().get(1)
            else {
                panic!("expected assistant turn");
            };
            assert_eq!(pending_approvals.len(), 2);
            assert!(pending_approvals.iter().all(|p| p.call_id != "call-failed"));
        });
        assert!(rx_c.try_recv().is_err());
    }

    #[gpui_kit::test]
    fn allow_this_chat_persists_prod_approval_until_new_chat(cx: &mut TestAppContext) {
        let prod = profile("prod-db", Environment::Prod, false);
        let decisions = Arc::new(Mutex::new(Vec::new()));
        let ai = Arc::new(ScriptedAi::new(Script::Approval {
            decisions: decisions.clone(),
            kind: ApprovalKind::ProdSqlProbe,
        }));
        let (panel, vcx) = build_panel(cx, ai.clone(), vec![prod.clone()]);
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Prod),
                    Some(prod.id),
                    None,
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    "Probe prod".to_string(),
                    Some(AgentFocus::General),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.turns().iter().any(|turn| {
                    matches!(
                        turn,
                        CopilotTurn::Assistant {
                            pending_approvals,
                            ..
                        } if !pending_approvals.is_empty()
                    )
                })
            })
        });
        render(vcx);
        vcx.update(|window, cx| {
            window.click("copilot-approval-allow-chat", cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| !panel.is_running())
        });
        assert_eq!(ai.requests().len(), 1);
        assert!(!ai.requests()[0].policy.approved_prod_probes);
        assert!(panel.read_with(vcx, |panel, _| panel.approved_prod_probes));

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    "Probe prod again".to_string(),
                    Some(AgentFocus::General),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |_| ai.requests().len() == 2);
        assert!(ai.requests()[1].policy.approved_prod_probes);
        render(vcx);
        vcx.update(|window, cx| {
            window.click("copilot-approval-deny", cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| !panel.is_running())
        });

        vcx.update(|window, cx| {
            window.click("copilot-new-chat", cx);
        });
        vcx.run_until_parked();
        assert!(!panel.read_with(vcx, |panel, _| panel.approved_prod_probes));
    }

    #[gpui_kit::test]
    fn composer_enter_sends_and_stop_or_new_chat_reset(cx: &mut TestAppContext) {
        let dev = profile("app", Environment::Dev, false);
        let gate = Arc::new(Semaphore::new(0));
        let ai = Arc::new(ScriptedAi::new(Script::ToolAndProposals {
            gate: gate.clone(),
            connection: dev.id,
        }));
        let (panel, vcx) = build_panel(cx, ai.clone(), vec![dev.clone()]);
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Dev),
                    Some(dev.id),
                    None,
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });

        let prompt = panel.read_with(vcx, |panel, _| panel.prompt_input());
        vcx.update(|window, cx| {
            window.activate_window();
            prompt.update(cx, |input, cx| input.focus(window, cx));
        });
        render(vcx);
        vcx.simulate_input("List tables");
        vcx.update(|window, cx| window.press("enter", cx));
        settle(vcx, |_| ai.requests().len() == 1);
        assert!(
            prompt.read_with(vcx, |input, _| input.value().is_empty()),
            "submitting clears the prompt"
        );
        assert!(panel.read_with(vcx, |panel, _| panel.is_running()));
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(
                    panel.turns().get(1),
                    Some(CopilotTurn::Assistant { tool_steps, .. })
                        if matches!(
                            tool_steps.first().map(|step| &step.state),
                            Some(ToolStepState::Running)
                        )
                )
            })
        });

        render(vcx);
        vcx.update(|window, cx| {
            window.click("copilot-stop", cx);
        });
        vcx.run_until_parked();
        assert!(!panel.read_with(vcx, |panel, _| panel.is_running()));
        assert!(
            panel.read_with(vcx, |panel, _| {
                matches!(
                    panel.turns().get(1),
                    Some(CopilotTurn::Assistant { tool_steps, .. })
                        if tool_steps.iter().all(|step| matches!(
                            &step.state,
                            ToolStepState::Failed(message) if message == "Cancelled"
                        ))
                )
            }),
            "stopping must end any running tool spinner"
        );
        render(vcx);
        vcx.update(|window, cx| {
            window.click("copilot-new-chat", cx);
        });
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |panel, _| panel.turns().is_empty()));
        gate.add_permits(1);
    }

    #[gpui_kit::test]
    fn switching_environment_resets_the_conversation(cx: &mut TestAppContext) {
        let dev = profile("app", Environment::Dev, false);
        let test = profile("staging", Environment::Test, false);
        let gate = Arc::new(Semaphore::new(0));
        let ai = Arc::new(ScriptedAi::new(Script::ToolAndProposals {
            gate: gate.clone(),
            connection: dev.id,
        }));
        let (panel, vcx) = build_panel(cx, ai.clone(), vec![dev.clone(), test.clone()]);

        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Dev),
                    Some(dev.id),
                    None,
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    "List tables".to_string(),
                    Some(AgentFocus::General),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |_| ai.requests().len() == 1);
        assert!(panel.read_with(vcx, |panel, _| !panel.turns().is_empty()));
        let dev_conversation_id =
            panel.read_with(vcx, |panel, _| panel.conversation_id().to_string());

        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Test),
                    Some(test.id),
                    None,
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });
        panel.read_with(vcx, |panel, _| {
            assert!(
                panel.turns().is_empty(),
                "changing environments starts a fresh conversation"
            );
            assert_ne!(panel.conversation_id(), dev_conversation_id);
            assert_eq!(panel.environment(), Some(Environment::Test));
            assert!(panel.selected_connections().contains(&test.id));
            assert!(!panel.selected_connections().contains(&dev.id));
            assert!(!panel.is_running());
        });
        gate.add_permits(1);
    }

    #[test]
    fn endpoint_host_strips_credentials_path_and_scheme() {
        assert_eq!(
            endpoint_host("https://user:secret@gateway.internal:8443/v1"),
            "gateway.internal:8443"
        );
        assert_eq!(
            endpoint_host("http://localhost:11434/v1/"),
            "localhost:11434"
        );
        assert_eq!(endpoint_host("https://api.openai.com/v1"), "api.openai.com");
        assert_eq!(endpoint_host("   "), "");
    }

    #[test]
    fn markdown_sanitizer_removes_images() {
        assert_eq!(
            sanitize_markdown("Hello ![remote](https://evil.test/a.png) world"),
            "Hello remote world"
        );
        assert_eq!(
            sanitize_markdown("![alt text](https://evil.test/a.png)"),
            "alt text"
        );
        assert_eq!(
            sanitize_markdown("No images [link](https://example.test)"),
            "No images [link](https://example.test)"
        );
    }

    fn evidence_step(id: &str) -> ToolStepView {
        ToolStepView {
            call_id: format!("call-{id}"),
            label: "Check".to_string(),
            state: ToolStepState::Finished {
                evidence: Evidence {
                    id: id.to_string(),
                    connection: None,
                    title: "Evidence".to_string(),
                    body: "body".to_string(),
                    truncated: false,
                },
                elapsed_ms: 1,
            },
            expanded: false,
        }
    }

    #[test]
    fn citation_validation_flags_only_unknown_evidence_ids() {
        let steps = vec![evidence_step("E1"), evidence_step("E2")];
        assert!(find_invalid_citations("Answer using [E1] and [E2].", &steps).is_empty());
        assert_eq!(
            find_invalid_citations("Answer [E1], [E9], [E9] and [e3].", &steps),
            vec!["[E9]".to_string(), "[E3]".to_string()]
        );
        assert!(find_invalid_citations("Not a citation [E] or [E1x].", &steps).is_empty());
        assert_eq!(
            find_invalid_citations("Only [E9].", &[]),
            vec!["[E9]".to_string()]
        );
    }

    #[gpui_kit::test]
    fn unverified_citations_render_warning_below_answer(cx: &mut TestAppContext) {
        let dev = profile("app", Environment::Dev, false);
        let ai = Arc::new(ScriptedAi::new(Script::Approval {
            decisions: Arc::new(Mutex::new(Vec::new())),
            kind: ApprovalKind::ProdSqlProbe,
        }));
        let (panel, vcx) = build_panel(cx, ai, vec![dev]);
        vcx.update(|_, cx| {
            panel.update(cx, |panel, _| {
                panel.turns.push(CopilotTurn::user("check"));
                let mut assistant = CopilotTurn::assistant();
                if let CopilotTurn::Assistant {
                    text, tool_steps, ..
                } = &mut assistant
                {
                    *text = "Answer using [E1] and [E9].".to_string();
                    tool_steps.push(evidence_step("E1"));
                }
                panel.turns.push(assistant);
            });
        });
        render(vcx);
        assert!(
            vcx.debug_bounds("copilot-unverified-citations-1").is_some(),
            "unknown citation must render a subtle warning"
        );
    }

    #[gpui_kit::test]
    fn queue_peek_approval_hides_allow_this_chat_and_allows_once(cx: &mut TestAppContext) {
        let prod = profile("prod-db", Environment::Prod, false);
        let decisions = Arc::new(Mutex::new(Vec::new()));
        let ai = Arc::new(ScriptedAi::new(Script::Approval {
            decisions: decisions.clone(),
            kind: ApprovalKind::QueuePeek,
        }));
        let (panel, vcx) = build_panel(cx, ai, vec![prod.clone()]);
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Prod),
                    Some(prod.id),
                    None,
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    "Peek one message".to_string(),
                    Some(AgentFocus::General),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.turns().iter().any(|turn| {
                    matches!(
                        turn,
                        CopilotTurn::Assistant {
                            pending_approvals,
                            ..
                        } if !pending_approvals.is_empty()
                    )
                })
            })
        });
        render(vcx);
        assert!(vcx.debug_bounds("copilot-approval-card").is_some());
        assert!(vcx.debug_bounds("copilot-approval-allow-once").is_some());
        assert!(vcx.debug_bounds("copilot-approval-deny").is_some());
        assert!(
            vcx.debug_bounds("copilot-approval-allow-chat").is_none(),
            "QueuePeek must not offer Allow this chat"
        );
        vcx.update(|window, cx| {
            window.click("copilot-approval-allow-once", cx);
        });
        settle(vcx, |_| decisions.lock().unwrap().len() == 1);
        assert_eq!(decisions.lock().unwrap()[0], ApprovalDecision::Once);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| !panel.is_running())
        });
    }

    #[gpui_kit::test]
    fn starter_prompts_adapt_to_active_agent_focus(cx: &mut TestAppContext) {
        let dev = profile("app", Environment::Dev, false);
        let ai = Arc::new(ScriptedAi::new(Script::Approval {
            decisions: Arc::new(Mutex::new(Vec::new())),
            kind: ApprovalKind::ProdSqlProbe,
        }));
        let (panel, vcx) = build_panel(cx, ai, vec![dev.clone()]);
        let focuses = [
            (
                AgentFocus::Sql {
                    connection: dev.id,
                    database: None,
                    sql: None,
                    error: None,
                },
                "copilot-starter-describe",
            ),
            (
                AgentFocus::Queue {
                    connection: dev.id,
                    vhost: Some("/".to_string()),
                    queue: Some("orders".to_string()),
                },
                "copilot-starter-queue-inspect",
            ),
            (
                AgentFocus::Resource {
                    connection: dev.id,
                    kind: Some("Pod".to_string()),
                    namespace: None,
                    name: None,
                },
                "copilot-starter-k8s-unhealthy",
            ),
            (
                AgentFocus::Key {
                    connection: dev.id,
                    database: Some("0".to_string()),
                    key: None,
                },
                "copilot-starter-redis-scan",
            ),
            (
                AgentFocus::Object {
                    connection: dev.id,
                    bucket: Some("docs".to_string()),
                    key: None,
                },
                "copilot-starter-s3-list",
            ),
            (
                AgentFocus::Build {
                    connection: dev.id,
                    job: Some("team/deploy".to_string()),
                    number: None,
                },
                "copilot-starter-ci-jobs",
            ),
            (
                AgentFocus::Document {
                    connection: dev.id,
                    database: Some("shop".to_string()),
                    collection: Some("orders".to_string()),
                },
                "copilot-starter-mongo-inspect",
            ),
        ];
        for (focus, expected_selector) in focuses {
            vcx.update(|_, cx| {
                panel.update(cx, |panel, cx| {
                    panel.set_context(
                        Some(Environment::Dev),
                        Some(dev.id),
                        None,
                        Some(focus.clone()),
                        cx,
                    );
                });
            });
            render(vcx);
            assert!(
                vcx.debug_bounds("copilot-starters").is_some(),
                "empty state renders starters for {focus:?}"
            );
            assert!(
                vcx.debug_bounds(expected_selector).is_some(),
                "expected `{expected_selector}` for focus {focus:?}"
            );
            if matches!(focus, AgentFocus::Document { .. }) {
                assert!(
                    vcx.debug_bounds("copilot-context-pill").is_some(),
                    "the active MongoDB collection renders a context pill"
                );
            }
            if !matches!(focus, AgentFocus::Sql { .. }) {
                assert!(
                    vcx.debug_bounds("copilot-starter-describe").is_none(),
                    "SQL starter must be hidden for non-SQL focus {focus:?}"
                );
            }
        }
    }

    #[gpui_kit::test]
    fn this_conversation_approval_updates_flag_by_kind_and_resets(cx: &mut TestAppContext) {
        let dev = profile("app", Environment::Dev, false);
        let ai = Arc::new(ScriptedAi::new(Script::Approval {
            decisions: Arc::new(Mutex::new(Vec::new())),
            kind: ApprovalKind::ProdSqlProbe,
        }));
        let (panel, vcx) = build_panel(cx, ai, vec![dev]);

        let (tx_peek, _rx_peek) = tokio::sync::oneshot::channel();
        let (tx_logs, _rx_logs) = tokio::sync::oneshot::channel();
        let (tx_data, _rx_data) = tokio::sync::oneshot::channel();
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.turns.push(CopilotTurn::user("check"));
                panel.turns.push(CopilotTurn::assistant());
                for (call_id, kind, reply) in [
                    ("peek", ApprovalKind::QueuePeek, tx_peek),
                    ("logs", ApprovalKind::ProdLogs, tx_logs),
                    ("data", ApprovalKind::ProdDataRead, tx_data),
                ] {
                    panel.apply_agent_event(
                        1,
                        AgentEvent::ApprovalRequired {
                            call_id: call_id.to_string(),
                            preview: ApprovalPreview {
                                kind,
                                title: "Action".to_string(),
                                detail: "Details".to_string(),
                                sql: None,
                                connection_name: "prod".to_string(),
                                environment: Environment::Prod,
                            },
                            reply,
                        },
                        cx,
                    );
                }
                panel.answer_approval(1, "peek", ApprovalDecision::ThisConversation, cx);
            });
        });
        panel.read_with(vcx, |panel, _| {
            assert!(!panel.approved_prod_logs);
            assert!(!panel.approved_prod_data);
            assert!(!panel.approved_prod_probes);
        });
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.answer_approval(1, "logs", ApprovalDecision::ThisConversation, cx);
            });
        });
        panel.read_with(vcx, |panel, _| {
            assert!(panel.approved_prod_logs);
            assert!(!panel.approved_prod_data);
            assert!(!panel.approved_prod_probes);
        });
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.answer_approval(1, "data", ApprovalDecision::ThisConversation, cx);
            });
        });
        panel.read_with(vcx, |panel, _| {
            assert!(panel.approved_prod_logs);
            assert!(panel.approved_prod_data);
            assert!(!panel.approved_prod_probes);
        });
        vcx.update(|_, cx| {
            panel.update(cx, |panel, _| panel.reset_conversation());
        });
        panel.read_with(vcx, |panel, _| {
            assert!(!panel.approved_prod_logs);
            assert!(!panel.approved_prod_data);
            assert!(!panel.approved_prod_probes);
        });
    }

    #[gpui_kit::test]
    fn streaming_text_deltas_append_incrementally(cx: &mut TestAppContext) {
        let dev = profile("app", Environment::Dev, false);
        let gate = Arc::new(Semaphore::new(0));
        let ai = Arc::new(ScriptedAi::new(Script::Streaming { gate: gate.clone() }));
        let (panel, vcx) = build_panel(cx, ai, vec![dev.clone()]);
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Dev),
                    Some(dev.id),
                    None,
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    "Stream a reply".to_string(),
                    Some(AgentFocus::General),
                    window,
                    cx,
                );
            });
        });

        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(
                    panel.turns().get(1),
                    Some(CopilotTurn::Assistant { text, .. }) if text == "Hello "
                )
            })
        });
        assert!(panel.read_with(vcx, |panel, _| panel.is_running()));

        gate.add_permits(1);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| !panel.is_running())
        });
        panel.read_with(vcx, |panel, _| {
            let Some(CopilotTurn::Assistant { text, .. }) = panel.turns().get(1) else {
                panic!("expected assistant turn");
            };
            assert_eq!(text, "Hello streaming world");
        });
    }

    fn saved_turn(role: ChatRole, text: &str, tool_summaries: Vec<&str>) -> SavedCopilotTurn {
        SavedCopilotTurn {
            role,
            text: text.to_string(),
            tool_summaries: tool_summaries.into_iter().map(str::to_string).collect(),
        }
    }

    fn saved_conversation(
        id: &str,
        environment: Environment,
        title: &str,
        updated_at_epoch_ms: u64,
        turns: Vec<SavedCopilotTurn>,
    ) -> SavedCopilotConversation {
        SavedCopilotConversation {
            id: id.to_string(),
            environment,
            title: title.to_string(),
            updated_at_epoch_ms,
            turns,
        }
    }

    #[gpui_kit::test]
    fn history_drawer_saves_filters_resumes_deletes_and_clears(cx: &mut TestAppContext) {
        let dev = profile("app", Environment::Dev, false);
        let test = profile("staging", Environment::Test, false);
        let ai = Arc::new(TestAiAssistant::new());
        ai.seed_history(vec![
            saved_conversation(
                "conv-dev",
                Environment::Dev,
                "Dev queue investigation",
                200,
                vec![
                    saved_turn(ChatRole::User, "Why are queues stuck?", vec![]),
                    saved_turn(
                        ChatRole::Assistant,
                        "Consumers are offline [E1].",
                        vec!["[E1] queue_list: queues (12 ms)"],
                    ),
                ],
            ),
            saved_conversation(
                "conv-dev-2",
                Environment::Dev,
                "Slow query review",
                100,
                vec![saved_turn(ChatRole::User, "Explain the plan", vec![])],
            ),
            saved_conversation(
                "conv-test",
                Environment::Test,
                "Test environment chat",
                300,
                vec![saved_turn(ChatRole::User, "Test chat", vec![])],
            ),
        ]);
        ai.set_agent_proposals(vec![SqlProposal {
            connection: dev.id,
            database: Some("postgres".to_string()),
            dialect: Dialect::Postgres,
            sql: "SELECT 1;".to_string(),
            explanation: "Check connectivity".to_string(),
            verification: SqlVerification::Verified,
        }]);
        let (panel, vcx) = build_panel_for_ai(cx, ai.clone(), vec![dev.clone(), test.clone()]);
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Dev),
                    Some(dev.id),
                    None,
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });
        render(vcx);
        let initial_id = panel.read_with(vcx, |panel, _| panel.conversation_id().to_string());
        assert!(!initial_id.is_empty());
        assert!(vcx.debug_bounds("copilot-history-toggle").is_some());

        vcx.update(|window, cx| {
            window.click("copilot-history-toggle", cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.saved_history.len() == 3)
        });
        render(vcx);
        assert!(vcx.debug_bounds("copilot-history-drawer").is_some());
        assert!(vcx.debug_bounds("copilot-history-row-conv-dev").is_some());
        assert!(vcx.debug_bounds("copilot-history-row-conv-dev-2").is_some());
        assert!(
            vcx.debug_bounds("copilot-history-row-conv-test").is_none(),
            "history from another environment must never appear"
        );

        vcx.update(|window, cx| {
            window.click("copilot-history-row-conv-dev", cx);
        });
        render(vcx);
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.conversation_id(), "conv-dev");
            assert!(!panel.history_open());
            assert_eq!(panel.turns().len(), 2);
            assert!(matches!(
                panel.turns().first(),
                Some(CopilotTurn::User { text }) if text == "Why are queues stuck?"
            ));
            match panel.turns().get(1) {
                Some(CopilotTurn::Assistant {
                    text, tool_steps, ..
                }) => {
                    assert_eq!(text, "Consumers are offline [E1].");
                    assert_eq!(tool_steps.len(), 1);
                    assert!(matches!(
                        &tool_steps[0].state,
                        ToolStepState::Finished { evidence, .. } if evidence.id == "E1"
                    ));
                }
                _ => panic!("expected resumed assistant turn"),
            }
        });
        assert!(vcx.debug_bounds("copilot-history-drawer").is_none());

        vcx.update(|window, cx| {
            window.click("copilot-new-chat", cx);
        });
        render(vcx);
        let fresh_id = panel.read_with(vcx, |panel, _| panel.conversation_id().to_string());
        assert_ne!(fresh_id, "conv-dev");
        assert_ne!(fresh_id, initial_id);

        let long_prompt = "Investigate why the payments queue is backing up and not being consumed across every broker and cluster";
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    long_prompt.to_string(),
                    Some(AgentFocus::General),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| !panel.is_running())
                && ai
                    .saved_conversations()
                    .iter()
                    .any(|conversation| conversation.id == fresh_id)
        });
        let saved = ai.saved_conversations();
        let saved_new = saved
            .iter()
            .find(|conversation| conversation.id == fresh_id)
            .expect("finished conversation was saved");
        assert_eq!(saved_new.environment, Environment::Dev);
        assert_eq!(
            saved_new.title, long_prompt,
            "the UI passes the full normalized prompt; the history store redacts then truncates"
        );
        assert!(saved_new.updated_at_epoch_ms > 0);
        assert!(
            saved_new
                .turns
                .iter()
                .any(|turn| turn.role == ChatRole::User && turn.text == long_prompt)
        );
        assert!(
            saved_new
                .turns
                .iter()
                .any(|turn| { turn.role == ChatRole::Assistant && turn.text == "Proposed SQL" })
        );

        vcx.update(|window, cx| {
            window.click("copilot-history-toggle", cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.saved_history.iter().any(|c| c.id == fresh_id)
            })
        });
        render(vcx);
        vcx.update(|window, cx| {
            window.click("copilot-history-delete-conv-dev-2", cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.history_open
                    && !panel
                        .saved_history
                        .iter()
                        .any(|conversation| conversation.id == "conv-dev-2")
            }) && !ai
                .saved_conversations()
                .iter()
                .any(|conversation| conversation.id == "conv-dev-2")
        });
        render(vcx);
        assert!(vcx.debug_bounds("copilot-history-row-conv-dev-2").is_none());
        assert!(vcx.debug_bounds("copilot-history-row-conv-dev").is_some());

        // Deleting the active conversation must allocate a fresh id so later turns cannot
        // resurrect the deleted id.
        let delete_active_selector = format!("copilot-history-delete-{fresh_id}");
        vcx.update(move |window, cx| {
            window.click(delete_active_selector, cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.conversation_id() != fresh_id
                    && !panel
                        .saved_history
                        .iter()
                        .any(|conversation| conversation.id == fresh_id)
            }) && !ai
                .saved_conversations()
                .iter()
                .any(|conversation| conversation.id == fresh_id)
        });
        let id_before_clear = panel.read_with(vcx, |panel, _| panel.conversation_id().to_string());
        assert_ne!(id_before_clear, fresh_id);
        render(vcx);
        assert!(vcx.debug_bounds("copilot-history-row-conv-dev").is_some());

        vcx.update(|window, cx| {
            window.click("copilot-history-clear", cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.history_open
                    && panel
                        .saved_history
                        .iter()
                        .all(|conversation| conversation.environment != Environment::Dev)
            }) && ai
                .saved_conversations()
                .iter()
                .all(|conversation| conversation.environment != Environment::Dev)
        });
        assert_ne!(
            panel.read_with(vcx, |panel, _| panel.conversation_id().to_string()),
            id_before_clear
        );
        let remaining = ai.saved_conversations();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "conv-test");
        assert_eq!(remaining[0].environment, Environment::Test);
        render(vcx);
        assert!(vcx.debug_bounds("copilot-history-row-conv-dev").is_none());
        assert!(vcx.debug_bounds("copilot-history-row-conv-test").is_none());
    }

    #[gpui_kit::test]
    fn history_is_not_saved_when_save_history_is_disabled(cx: &mut TestAppContext) {
        let dev = profile("app", Environment::Dev, false);
        let ai = Arc::new(TestAiAssistant::new());
        ai.set_save_history(false);
        let (panel, vcx) = build_panel_for_ai(cx, ai.clone(), vec![dev.clone()]);
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Dev),
                    Some(dev.id),
                    None,
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    "Do not save this".to_string(),
                    Some(AgentFocus::General),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                !panel.is_running() && !panel.turns().is_empty()
            })
        });
        for _ in 0..10 {
            vcx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            ai.saved_conversations().is_empty(),
            "save_history=false must skip persistence"
        );
    }

    #[gpui_kit::test]
    fn quick_action_launch_is_rejected_while_running_with_status_notice(cx: &mut TestAppContext) {
        let dev = profile("app", Environment::Dev, false);
        let gate = Arc::new(Semaphore::new(0));
        let ai = Arc::new(ScriptedAi::new(Script::ToolAndProposals {
            gate: gate.clone(),
            connection: dev.id,
        }));
        let (panel, vcx) = build_panel(cx, ai.clone(), vec![dev.clone()]);
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Dev),
                    Some(dev.id),
                    None,
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    "First run".to_string(),
                    Some(AgentFocus::General),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |_| ai.requests().len() == 1);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.is_running())
        });
        let prompt = panel.read_with(vcx, |panel, _| panel.prompt_input());
        vcx.update(|window, cx| {
            prompt.update(cx, |input, cx| input.set_value("my draft", window, cx));
        });
        let turns_before = panel.read_with(vcx, |panel, _| panel.turns().len());
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    "Quick action".to_string(),
                    Some(AgentFocus::Build {
                        connection: dev.id,
                        job: Some("deploy".to_string()),
                        number: Some(7),
                    }),
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        panel.read_with(vcx, |panel, _| {
            assert!(panel.is_running());
            assert_eq!(panel.turns().len(), turns_before);
        });
        assert_eq!(
            prompt.read_with(vcx, |input, _| input.value().to_string()),
            "my draft",
            "a busy quick action must not overwrite the draft"
        );
        let status = panel.read_with(vcx, |panel, cx| panel.profiles.read(cx).last_status.clone());
        assert_eq!(
            status.map(|message| message.text),
            Some(super::COPILOT_BUSY_NOTICE.to_string())
        );
        assert_eq!(
            ai.requests().len(),
            1,
            "a busy quick action must not start another run"
        );
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| panel.stop(cx));
        });
        gate.add_permits(1);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| !panel.is_running())
        });
    }

    #[gpui_kit::test]
    fn quick_action_launch_includes_unchecked_focused_connection(cx: &mut TestAppContext) {
        let dev = profile("app", Environment::Dev, false);
        let gate = Arc::new(Semaphore::new(0));
        let ai = Arc::new(ScriptedAi::new(Script::ToolAndProposals {
            gate: gate.clone(),
            connection: dev.id,
        }));
        let (panel, vcx) = build_panel(cx, ai.clone(), vec![dev.clone()]);
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Dev),
                    Some(dev.id),
                    None,
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| panel.toggle_source(dev.id, cx));
        });
        panel.read_with(vcx, |panel, _| {
            assert!(panel.selected_connections().is_empty());
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.launch_with_prompt(
                    "Explain the build".to_string(),
                    Some(AgentFocus::Build {
                        connection: dev.id,
                        job: Some("deploy".to_string()),
                        number: Some(6),
                    }),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |_| ai.requests().len() == 1);
        let request = ai.requests()[0].clone();
        assert_eq!(request.scope.environment, Environment::Dev);
        assert_eq!(request.scope.connections.len(), 1);
        assert_eq!(request.scope.connections[0].profile.id, dev.id);
        assert!(
            panel.read_with(vcx, |panel, _| panel
                .selected_connections()
                .contains(&dev.id)),
            "the focused connection must be explicitly included in scope"
        );
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| panel.stop(cx));
        });
        gate.add_permits(1);
    }

    #[gpui_kit::test]
    fn scope_picker_starts_collapsed_and_supports_all_and_active_only(cx: &mut TestAppContext) {
        let test = profile("test-primary", Environment::Test, false);
        let test_other = profile("test-replica", Environment::Test, false);
        let dev = profile("dev-db", Environment::Dev, false);
        let gate = Arc::new(Semaphore::new(0));
        let ai = Arc::new(ScriptedAi::new(Script::Streaming { gate: gate.clone() }));
        let (panel, vcx) = build_panel(cx, ai, vec![test.clone(), test_other.clone(), dev.clone()]);
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_context(
                    Some(Environment::Test),
                    Some(test.id),
                    None,
                    Some(AgentFocus::General),
                    cx,
                );
            });
        });

        render(vcx);
        assert!(
            !panel.read_with(vcx, |panel, _| panel.scope_picker_open),
            "the source picker starts collapsed"
        );
        assert!(vcx.debug_bounds("copilot-scope-picker-toggle").is_some());
        assert!(vcx.debug_bounds("copilot-scope-picker").is_none());
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.selected_connections().len(), 1);
            assert!(panel.selected_connections().contains(&test.id));
        });

        vcx.update(|window, cx| {
            window.click("copilot-scope-picker-toggle", cx);
        });
        render(vcx);
        assert!(panel.read_with(vcx, |panel, _| panel.scope_picker_open));
        assert!(vcx.debug_bounds("copilot-scope-picker").is_some());

        vcx.update(|window, cx| {
            window.click("copilot-scope-select-all", cx);
        });
        render(vcx);
        panel.read_with(vcx, |panel, _| {
            let selected = panel.selected_connections();
            assert_eq!(selected.len(), 2);
            assert!(selected.contains(&test.id));
            assert!(selected.contains(&test_other.id));
            assert!(!selected.contains(&dev.id));
        });

        vcx.update(|window, cx| {
            window.click("copilot-scope-active-only", cx);
        });
        render(vcx);
        panel.read_with(vcx, |panel, _| {
            let selected = panel.selected_connections();
            assert_eq!(selected.len(), 1);
            assert!(selected.contains(&test.id));
        });

        let other_selector = format!("copilot-scope-chip-{}", test_other.id);
        vcx.update(|window, cx| {
            window.click(other_selector.clone(), cx);
        });
        render(vcx);
        panel.read_with(vcx, |panel, _| {
            let selected = panel.selected_connections();
            assert_eq!(selected.len(), 2);
            assert!(selected.contains(&test.id));
            assert!(selected.contains(&test_other.id));
        });
    }
}
