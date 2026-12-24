//! RabbitMQ virtual host browser: queues, exchanges, message peeking and test publishes.
//!
//! The panel borrows the [`QueueProvider`] capability from [`ConnectionManager`]. Lists are
//! virtualized, and the detail pane keeps the selected queue, the last peeked messages and the
//! publish form. Every request is guarded by a generation counter so switching virtual host or
//! refreshing drops stale results.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel as DockPanel, PanelEvent};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, IndexPath, Sizable as _, StyledExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    AgentFocus, ConnectionProfile, ExchangeInfo, PeekedMessage, PublishRequest, QueueInfo,
    ServiceKind,
};
use uuid::Uuid;

use crate::connection_color;
use crate::connections::{ConnectionEvent, ConnectionManager, ConnectionStatus};
use crate::icons::{Lucide, service_brand_icon};
use crate::runtime;
use crate::session::SavedTab;
use crate::state::{ProfilesModel, StatusMessage};
use crate::syntax::{detect_language, format_preview_body, highlight_text};

/// Height of the compact single-row toolbar.
const TOOLBAR_HEIGHT: Pixels = px(40.);

/// Height of one virtualized table row.
const ROW_HEIGHT: Pixels = px(26.);

/// Number of messages read by one peek.
const PEEK_COUNT: usize = 5;

/// Events raised by [`QueuePanel`] so the workspace can drop its tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueuePanelEvent {
    /// The panel left the dock; the tab for this connection can be forgotten.
    Closed(Uuid),
    /// The user asked the AI Copilot to investigate the selected queue.
    OpenCopilot {
        /// Queue context to pass to the Copilot.
        focus: AgentFocus,
        /// Prefilled or immediately launched prompt.
        prompt: String,
    },
    /// The persisted state of the panel changed and should be saved.
    SessionChanged,
}

/// Which list the toolbar tab selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueTab {
    /// Queues of the virtual host.
    Queues,
    /// Exchanges of the virtual host.
    Exchanges,
}

impl QueueTab {
    fn label(self) -> &'static str {
        match self {
            Self::Queues => "Queues",
            Self::Exchanges => "Exchanges",
        }
    }
}

/// A dockable queue browser bound to one connection profile.
pub struct QueuePanel {
    profile: ConnectionProfile,
    read_only: bool,
    missing: bool,
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    focus_handle: FocusHandle,

    vhosts: Vec<String>,
    vhost: String,
    vhost_select: Entity<SelectState<Vec<SharedString>>>,
    tab: QueueTab,

    queues: Vec<QueueInfo>,
    exchanges: Vec<ExchangeInfo>,
    loading: bool,

    selected: Option<String>,
    peeked: Vec<PeekedMessage>,
    peeking: bool,

    publish_open: bool,
    publish_exchange: Entity<InputState>,
    publish_routing_key: Entity<InputState>,
    publish_payload: Entity<TextareaState>,
    publishing: bool,

    status: Option<StatusMessage>,
    generation: u64,
    scroll: UniformListScrollHandle,
    vhost_task: Option<Task<()>>,
    list_task: Option<Task<()>>,
    peek_task: Option<Task<()>>,
    publish_task: Option<Task<()>>,
    needs_connect: bool,
    _subscriptions: Vec<Subscription>,
}

impl QueuePanel {
    /// Builds the panel state and leases the connection without touching the network.
    fn build(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let vhost = profile
            .database
            .clone()
            .filter(|database| !database.trim().is_empty())
            .unwrap_or_else(|| "/".to_string());
        let vhost_select = cx.new(|cx| {
            SelectState::new(
                Vec::<SharedString>::new(),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let publish_exchange =
            cx.new(|cx| InputState::new(window, cx).placeholder("Exchange (empty = default)"));
        let publish_routing_key =
            cx.new(|cx| InputState::new(window, cx).placeholder("Routing key"));
        let publish_payload = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Message payload")
                .default_value("{\n  \"hello\": \"kestrel\"\n}")
                .auto_grow(3, 10)
        });

        let mut this = Self {
            read_only: profile.read_only,
            profile,
            missing: false,
            profiles,
            connections: connections.clone(),
            focus_handle: cx.focus_handle(),
            vhosts: Vec::new(),
            vhost,
            vhost_select,
            tab: QueueTab::Queues,
            queues: Vec::new(),
            exchanges: Vec::new(),
            loading: false,
            selected: None,
            peeked: Vec::new(),
            peeking: false,
            publish_open: false,
            publish_exchange,
            publish_routing_key,
            publish_payload,
            publishing: false,
            status: None,
            generation: 0,
            scroll: UniformListScrollHandle::new(),
            vhost_task: None,
            list_task: None,
            peek_task: None,
            publish_task: None,
            needs_connect: false,
            _subscriptions: Vec::new(),
        };
        this.subscribe(window, cx);
        let id = this.profile.id;
        connections.update(cx, |manager, _| manager.add_lease(id));
        this
    }

    /// Opens the shared session and loads the virtual host list.
    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.profile.id;
        self.connections
            .update(cx, |manager, cx| manager.ensure_connected(id, cx));
        self.load_vhosts(window, cx);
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
        vhost: String,
        exchanges: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(profile, profiles, connections, window, cx);
        this.vhost = vhost;
        this.tab = if exchanges {
            QueueTab::Exchanges
        } else {
            QueueTab::Queues
        };
        this.needs_connect = true;
        this
    }

    /// Persisted session description of this panel.
    pub fn saved_tab(&self, _cx: &App) -> SavedTab {
        SavedTab::Queue {
            connection_id: self.profile.id,
            vhost: self.vhost.clone(),
            exchanges: self.tab == QueueTab::Exchanges,
        }
    }

    /// The profile this panel is bound to.
    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    /// Focus context for the AI Copilot.
    pub fn agent_focus(&self) -> AgentFocus {
        AgentFocus::Queue {
            connection: self.profile.id,
            vhost: Some(self.vhost.clone()),
            queue: self.selected.clone(),
        }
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
        self.queues.clear();
        self.exchanges.clear();
        self.selected = None;
        self.peeked.clear();
        self.status = None;
        cx.notify();
    }

    /// Switches to `vhost` and reloads the queues of it.
    pub fn focus_vhost(&mut self, vhost: String, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.vhost != vhost;
        self.vhost = vhost;
        let position = self.vhosts.iter().position(|known| *known == self.vhost);
        if let Some(position) = position {
            self.vhost_select.update(cx, |select, cx| {
                select.set_selected_index(Some(IndexPath::new(position)), window, cx);
            });
        }
        if changed {
            self.queues.clear();
            self.exchanges.clear();
            self.selected = None;
            self.peeked.clear();
        }
        self.load_active(window, cx);
        if changed {
            cx.emit(QueuePanelEvent::SessionChanged);
        }
    }

    fn subscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let select = self.vhost_select.clone();
        self._subscriptions.push(cx.subscribe_in(
            &select,
            window,
            |this, _, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                let SelectEvent::Confirm(Some(vhost)) = event else {
                    return;
                };
                this.focus_vhost(vhost.to_string(), window, cx);
            },
        ));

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
                    ConnectionStatus::Ready => this.load_vhosts(window, cx),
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

    fn load_vhosts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider) = self.connections.read(cx).queues(self.profile.id) else {
            self.connections.update(cx, |manager, cx| {
                manager.ensure_connected(self.profile.id, cx)
            });
            return;
        };

        self.loading = true;
        let task = runtime::spawn_io(cx, async move { provider.list_vhosts().await });
        self.vhost_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(vhosts) => {
                    this.vhosts = vhosts;
                    let previous_vhost = this.vhost.clone();
                    if !this.vhosts.contains(&this.vhost)
                        && let Some(first) = this.vhosts.first().cloned()
                    {
                        this.vhost = first;
                    }
                    let changed = this.vhost != previous_vhost;
                    let items: Vec<SharedString> = this
                        .vhosts
                        .iter()
                        .map(|vhost| SharedString::from(vhost.clone()))
                        .collect();
                    let position = this
                        .vhosts
                        .iter()
                        .position(|vhost| *vhost == this.vhost)
                        .unwrap_or(0);
                    this.vhost_select.update(cx, |select, cx| {
                        select.set_items(items, window, cx);
                        select.set_selected_index(Some(IndexPath::new(position)), window, cx);
                    });
                    this.load_active(window, cx);
                    if changed {
                        cx.emit(QueuePanelEvent::SessionChanged);
                    }
                }
                Err(err) => {
                    this.loading = false;
                    this.set_error(format!("Could not list virtual hosts: {err}"), cx);
                }
            });
        }));
    }

    /// Loads the list of the active tab.
    fn load_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.missing {
            return;
        }
        let Some(provider) = self.connections.read(cx).queues(self.profile.id) else {
            self.connections.update(cx, |manager, cx| {
                manager.ensure_connected(self.profile.id, cx)
            });
            return;
        };

        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let vhost = self.vhost.clone();
        if self.tab == QueueTab::Queues {
            self.queues.clear();
        } else {
            self.exchanges.clear();
        }
        self.loading = true;
        self.status = None;
        cx.notify();

        let tab = self.tab;
        let task = runtime::spawn_io(cx, async move {
            match tab {
                QueueTab::Queues => provider.list_queues(&vhost).await.map(LoadedList::Queues),
                QueueTab::Exchanges => provider
                    .list_exchanges(&vhost)
                    .await
                    .map(LoadedList::Exchanges),
            }
        });
        self.list_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(LoadedList::Queues(queues)) => this.queues = queues,
                    Ok(LoadedList::Exchanges(exchanges)) => this.exchanges = exchanges,
                    Err(err) => this.set_error(format!("Could not load the list: {err}"), cx),
                }
                cx.notify();
            });
        }));
    }

    fn select_tab(&mut self, tab: QueueTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        let empty = match tab {
            QueueTab::Queues => self.queues.is_empty(),
            QueueTab::Exchanges => self.exchanges.is_empty(),
        };
        cx.notify();
        if empty {
            self.load_active(window, cx);
        }
        cx.emit(QueuePanelEvent::SessionChanged);
    }

    fn select_queue(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(name.clone());
        self.peeked.clear();
        self.status = None;
        if self.publish_routing_key.read(cx).value().trim().is_empty() {
            self.publish_routing_key.update(cx, |input, cx| {
                input.set_value(name, window, cx);
            });
        }
        cx.notify();
        cx.emit(QueuePanelEvent::SessionChanged);
    }

    /// Whether peeking is blocked because a read-only connection selected a quorum queue.
    fn quorum_peek_blocked(&self) -> bool {
        self.read_only
            && self
                .selected_queue_info()
                .is_some_and(|queue| queue.is_quorum())
    }

    /// Reads a few messages without acknowledging them.
    fn peek(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quorum_peek_blocked() {
            self.set_error(
                "Peeking is disabled on read-only connections for quorum queues: requeueing \
                 increments the delivery count"
                    .to_string(),
                cx,
            );
            return;
        }
        let Some(queue) = self.selected.clone() else {
            return;
        };
        let Some(provider) = self.connections.read(cx).queues(self.profile.id) else {
            return;
        };
        let vhost = self.vhost.clone();
        let queue_label = queue.clone();
        self.peeking = true;
        self.status = None;
        cx.notify();

        let task = runtime::spawn_io(cx, async move {
            provider.peek_messages(&vhost, &queue, PEEK_COUNT).await
        });
        self.peek_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                this.peeking = false;
                match result {
                    Ok(messages) => {
                        this.peeked = messages;
                        this.status = Some(StatusMessage::success(format!(
                            "Peeked {} message(s) from {queue_label}",
                            this.peeked.len()
                        )));
                    }
                    Err(err) => this.set_error(format!("Could not peek messages: {err}"), cx),
                }
                cx.notify();
            });
        }));
    }

    fn toggle_publish(&mut self, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        self.publish_open = !self.publish_open;
        cx.notify();
    }

    /// Publishes the form content through the remembered exchange.
    fn publish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(provider) = self.connections.read(cx).queues(self.profile.id) else {
            return;
        };
        let exchange = self.publish_exchange.read(cx).value().trim().to_string();
        let routing_key = self.publish_routing_key.read(cx).value().trim().to_string();
        let payload = self.publish_payload.read(cx).value().to_string();
        if routing_key.is_empty() {
            self.set_error("A routing key is required".to_string(), cx);
            return;
        }
        if payload.trim().is_empty() {
            self.set_error("The payload must not be empty".to_string(), cx);
            return;
        }
        let vhost = self.vhost.clone();
        self.publishing = true;
        cx.notify();

        let request = PublishRequest {
            routing_key,
            payload,
            headers: Vec::new(),
            content_type: Some("application/json".to_string()),
        };
        let task = runtime::spawn_io(cx, async move {
            provider.publish_message(&vhost, &exchange, request).await
        });
        self.publish_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                this.publishing = false;
                match result {
                    Ok(outcome) if outcome.routed => {
                        this.report(StatusMessage::success("Message published and routed"), cx)
                    }
                    Ok(_) => this.report(
                        StatusMessage::error("Message published but routed to no queue"),
                        cx,
                    ),
                    Err(err) => this.set_error(format!("Publish failed: {err}"), cx),
                }
                cx.notify();
            });
        }));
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
        self.vhost_task = None;
        self.list_task = None;
        self.peek_task = None;
        self.publish_task = None;
        self.loading = false;
        self.peeking = false;
        self.publishing = false;
        self.generation = self.generation.wrapping_add(1);
    }

    fn session_status(&self, cx: &App) -> ConnectionStatus {
        self.connections.read(cx).status(self.profile.id)
    }

    fn selected_queue_info(&self) -> Option<&QueueInfo> {
        let selected = self.selected.as_deref()?;
        self.queues.iter().find(|queue| queue.name == selected)
    }

    #[cfg(test)]
    pub(crate) fn queue_len(&self) -> usize {
        self.queues.len()
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let connected = self.session_status(cx) == ConnectionStatus::Ready;
        let toolbar_bg = self
            .profile
            .color
            .map(|color| connection_color::toolbar_tint(color, theme.is_dark()))
            .unwrap_or_else(|| theme.secondary.opacity(0.5));

        h_flex()
            .id("queue-toolbar")
            .debug_selector(|| "queue-toolbar".to_string())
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
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("VHost"),
            )
            .child(
                h_flex()
                    .id("queue-vhost-select")
                    .debug_selector(|| "queue-vhost-select".to_string())
                    .flex_shrink_0()
                    .w(px(130.))
                    .h(px(24.))
                    .items_center()
                    .child(
                        Select::new(&self.vhost_select)
                            .small()
                            .w(px(130.))
                            .menu_width(px(180.))
                            .accessibility_label("Virtual host"),
                    ),
            )
            .child(div().w(px(1.)).h(px(18.)).bg(theme.border).flex_shrink_0())
            .child(self.tab_button(QueueTab::Queues, cx))
            .child(self.tab_button(QueueTab::Exchanges, cx))
            .child(div().flex_1().min_w_0())
            .child(
                Button::new("queue-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .accessibility_label("Refresh")
                    .tooltip("Reload the active list")
                    .loading(self.loading)
                    .disabled(!connected)
                    .on_click(cx.listener(|this, _, window, cx| this.load_active(window, cx))),
            )
            .child(
                Button::new("queue-publish-toggle")
                    .small()
                    .icon(Lucide::Send)
                    .label("Publish")
                    .when(self.publish_open, |this| this.primary())
                    .when(!self.publish_open, |this| this.ghost())
                    .tooltip("Show the test message form")
                    .disabled(self.read_only)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_publish(cx))),
            )
            .when(self.read_only, |this| {
                this.child(Tag::danger().small().child("READ-ONLY"))
            })
            .into_any_element()
    }

    fn tab_button(&self, tab: QueueTab, cx: &mut Context<Self>) -> Button {
        let selected = self.tab == tab;
        Button::new(match tab {
            QueueTab::Queues => "queue-tab-queues",
            QueueTab::Exchanges => "queue-tab-exchanges",
        })
        .small()
        .label(tab.label())
        .when(selected, |this| this.primary())
        .when(!selected, |this| this.ghost())
        .on_click(cx.listener(move |this, _, window, cx| this.select_tab(tab, window, cx)))
    }

    fn render_table_header(&self, cx: &App) -> AnyElement {
        let theme = cx.theme().clone();
        let mut header = h_flex()
            .flex_shrink_0()
            .w_full()
            .h(px(26.))
            .px_2()
            .gap_2()
            .items_center()
            .bg(theme.secondary.opacity(0.4))
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.muted_foreground);
        header = header.child(div().flex_1().min_w_0().child("Name"));
        match self.tab {
            QueueTab::Queues => {
                for (label, width) in [
                    ("State", 76.),
                    ("Ready", 56.),
                    ("Unacked", 64.),
                    ("Consumers", 76.),
                    ("In/s", 52.),
                    ("Out/s", 52.),
                ] {
                    header =
                        header.child(div().w(px(width)).flex_shrink_0().text_right().child(label));
                }
            }
            QueueTab::Exchanges => {
                header = header
                    .child(div().w(px(80.)).flex_shrink_0().child("Type"))
                    .child(
                        div()
                            .w(px(64.))
                            .flex_shrink_0()
                            .text_right()
                            .child("Durable"),
                    )
                    .child(
                        div()
                            .w(px(64.))
                            .flex_shrink_0()
                            .text_right()
                            .child("Internal"),
                    );
            }
        }
        header.into_any_element()
    }

    fn render_queues(&self, cx: &mut Context<Self>) -> AnyElement {
        let queues = Rc::new(self.queues.clone());
        let selected = self.selected.clone();
        let entity = cx.entity().downgrade();
        let item_count = queues.len();
        uniform_list("queue-rows", item_count, move |range, _window, cx| {
            range
                .map(|index| {
                    let queue = queues[index].clone();
                    let is_selected = selected.as_deref() == Some(queue.name.as_str());
                    let click_name = queue.name.clone();
                    let click_entity = entity.clone();
                    let theme = cx.theme().clone();
                    let tone = match queue.state.as_str() {
                        "running" => theme.success,
                        "idle" => theme.muted_foreground,
                        _ => theme.warning,
                    };
                    let mut row = h_flex()
                        .id(("queue-row", index))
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
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1p5()
                                .items_center()
                                .child(div().size(px(6.)).rounded_full().flex_shrink_0().bg(tone))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .whitespace_nowrap()
                                        .child(queue.name.clone()),
                                ),
                        )
                        .child(cell(queue.state.clone(), 76.))
                        .child(cell(queue.messages_ready.to_string(), 56.))
                        .child(cell(queue.messages_unacked.to_string(), 64.))
                        .child(cell(queue.consumers.to_string(), 76.))
                        .child(cell(rate(queue.publish_rate), 52.))
                        .child(cell(rate(queue.deliver_rate), 52.));
                    row = row.on_click(move |_, window, cx| {
                        let _ = click_entity.update(cx, |this, cx| {
                            this.select_queue(click_name.clone(), window, cx);
                        });
                    });
                    row.into_any_element()
                })
                .collect::<Vec<_>>()
        })
        .track_scroll(&self.scroll)
        .size_full()
        .into_any_element()
    }

    fn render_exchanges(&self, cx: &mut Context<Self>) -> AnyElement {
        let exchanges = Rc::new(self.exchanges.clone());
        let entity = cx.entity().downgrade();
        let item_count = exchanges.len();
        uniform_list("exchange-rows", item_count, move |range, _window, cx| {
            range
                .map(|index| {
                    let exchange = exchanges[index].clone();
                    let name = exchange.name.clone();
                    let click_entity = entity.clone();
                    h_flex()
                        .id(("exchange-row", index))
                        .h(ROW_HEIGHT)
                        .w_full()
                        .min_w_0()
                        .px_2()
                        .gap_2()
                        .items_center()
                        .text_xs()
                        .cursor_pointer()
                        .hover(|this| this.bg(cx.theme().list_hover))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .whitespace_nowrap()
                                .child(name.clone()),
                        )
                        .child(cell(exchange.kind.clone(), 80.))
                        .child(cell(if exchange.durable { "yes" } else { "no" }, 64.))
                        .child(cell(if exchange.internal { "yes" } else { "no" }, 64.))
                        .on_click(move |_, window, cx| {
                            let _ = click_entity.update(cx, |this, cx| {
                                this.publish_exchange.update(cx, |input, cx| {
                                    input.set_value(name.clone(), window, cx);
                                });
                                this.publish_open = !this.read_only;
                                cx.notify();
                            });
                        })
                        .into_any_element()
                })
                .collect::<Vec<_>>()
        })
        .track_scroll(&self.scroll)
        .size_full()
        .into_any_element()
    }

    fn render_list(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let header = self.render_table_header(cx);
        let body: AnyElement = if self.loading && self.active_is_empty() {
            centered_spinner(&theme, "Loading…")
        } else if self.active_is_empty() {
            centered_message(&theme, "Nothing to show for this virtual host.")
        } else {
            match self.tab {
                QueueTab::Queues => self.render_queues(cx),
                QueueTab::Exchanges => self.render_exchanges(cx),
            }
        };

        v_flex()
            .size_full()
            .min_h_0()
            .bg(theme.background)
            .child(header)
            .child(div().flex_1().min_h_0().w_full().child(body))
            .into_any_element()
    }

    fn active_is_empty(&self) -> bool {
        match self.tab {
            QueueTab::Queues => self.queues.is_empty(),
            QueueTab::Exchanges => self.exchanges.is_empty(),
        }
    }

    fn render_details(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(name) = self.selected.clone() else {
            return v_flex()
                .id("queue-details-empty")
                .debug_selector(|| "queue-details-empty".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Select a queue to inspect it"),
                )
                .into_any_element();
        };

        let queue = self.selected_queue_info().cloned();
        let quorum_peek_blocked = self.quorum_peek_blocked();
        let mut content = v_flex()
            .id("queue-details-scroll")
            .debug_selector(|| "queue-details".to_string())
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_scroll()
            .overflow_x_hidden()
            .p_3()
            .gap_3();

        let queue_row = h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .font_semibold()
                    .truncate()
                    .whitespace_nowrap()
                    .child(name.clone()),
            )
            .child(
                Button::new("queue-investigate-ai")
                    .ghost()
                    .xsmall()
                    .icon(Lucide::Sparkles)
                    .label("Investigate Queue")
                    .tooltip("Ask Copilot to investigate this queue")
                    .debug_selector(|| "queue-investigate-ai".to_string())
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.emit(QueuePanelEvent::OpenCopilot {
                            focus: this.agent_focus(),
                            prompt: "Investigate why this queue is backing up or not being consumed. Check queue state, consumers, bindings, Kubernetes workloads/logs, and recent deploys.".to_string(),
                        });
                    })),
            );
        let mut header = v_flex().w_full().min_w_0().gap_1().child(queue_row);
        if let Some(queue) = &queue {
            header = header.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Tag::secondary().small().child(queue.state.clone()))
                    .child(format!("{} ready", queue.messages_ready))
                    .child(format!("{} unacked", queue.messages_unacked))
                    .child(format!("{} consumers", queue.consumers)),
            );
        }
        content = content.child(header);

        content = content.child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    Button::new("queue-peek")
                        .small()
                        .primary()
                        .icon(Lucide::Eye)
                        .label("Peek Messages")
                        .loading(self.peeking)
                        .disabled(self.peeking || quorum_peek_blocked)
                        .tooltip(if quorum_peek_blocked {
                            "Peeking is disabled for quorum queues on read-only connections"
                        } else {
                            "Read messages and requeue them"
                        })
                        .on_click(cx.listener(|this, _, window, cx| this.peek(window, cx))),
                )
                .when(self.peeking, |this| this.child(Spinner::new().xsmall())),
        );

        content = content.child(
            h_flex()
                .gap_2()
                .items_start()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(IconName::TriangleAlert)
                .child(div().flex_1().min_w_0().child(
                    "Peeking reads messages and requeues them without acknowledging: each \
                     peeked message stays in the queue and is marked redelivered=true.",
                )),
        );

        if quorum_peek_blocked {
            content = content.child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .text_xs()
                    .text_color(theme.warning)
                    .child(IconName::TriangleAlert)
                    .child(div().flex_1().min_w_0().child(
                        "Peeking is disabled on read-only connections for quorum queues: \
                         requeueing increments the delivery count on quorum queues.",
                    )),
            );
        }

        if !self.peeked.is_empty() {
            let mut list = v_flex().gap_2().child(
                div()
                    .text_xs()
                    .font_medium()
                    .text_color(theme.muted_foreground)
                    .child(format!("{} peeked message(s)", self.peeked.len())),
            );
            for (index, message) in self.peeked.iter().enumerate() {
                let content_type = message.properties.iter().find_map(|(key, value)| {
                    let key = key.to_ascii_lowercase().replace('-', "_");
                    (key == "content_type").then_some(value.as_str())
                });
                let language = detect_language(None, content_type, &message.payload)
                    .or_else(|| sniff_structured_payload(&message.payload));
                let payload = format_preview_body(language, &message.payload);
                let payload_view: AnyElement = match language {
                    Some(language) => highlight_text(&payload, language, &theme).into_any_element(),
                    None => div().child(payload).into_any_element(),
                };
                let mut card = v_flex()
                    .id(("queue-peeked", index))
                    .gap_1()
                    .p_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.3))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(div().flex_1().min_w_0().truncate().child(format!(
                                "{} → {}",
                                display_exchange(&message.exchange),
                                message.routing_key
                            )))
                            .when(message.redelivered, |this| {
                                this.child(Tag::warning().small().child("redelivered"))
                            })
                            .when(language.is_none(), |this| {
                                this.child(
                                    Tag::secondary()
                                        .small()
                                        .child(message.payload_encoding.clone()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .text_xs()
                            .child(payload_view),
                    );
                for (key, value) in &message.properties {
                    card = card.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{key}: {value}")),
                    );
                }
                list = list.child(card);
            }
            content = content.child(list);
        }

        if self.publish_open && !self.read_only {
            content = content.child(
                v_flex()
                    .gap_2()
                    .p_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(theme.muted_foreground)
                            .child("Publish test message"),
                    )
                    .child(Input::new(&self.publish_exchange).small().w_full())
                    .child(Input::new(&self.publish_routing_key).small().w_full())
                    .child(
                        Textarea::new(&self.publish_payload)
                            .small()
                            .w_full()
                            .h(px(90.)),
                    )
                    .child(
                        h_flex().justify_end().child(
                            Button::new("queue-publish")
                                .primary()
                                .small()
                                .icon(Lucide::Send)
                                .label("Publish")
                                .loading(self.publishing)
                                .disabled(self.publishing)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.publish(window, cx)),
                                ),
                        ),
                    ),
            );
        }

        div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_x_hidden()
            .border_l_1()
            .border_color(theme.border)
            .child(content)
            .into_any_element()
    }

    fn render_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let list = self.render_list(cx);
        let details = self.render_details(cx);

        h_resizable("queue-split")
            .child(
                resizable_panel()
                    .size_range(px(60.)..Pixels::MAX)
                    .child(list),
            )
            .child(
                resizable_panel()
                    .size(px(360.))
                    .size_range(px(60.)..px(560.))
                    .child(details),
            )
            .into_any_element()
    }
}

/// Result of one list request, so one task can serve both tabs.
enum LoadedList {
    Queues(Vec<QueueInfo>),
    Exchanges(Vec<ExchangeInfo>),
}

/// A fixed-width, right aligned table cell.
fn cell(value: impl Into<SharedString>, width: f32) -> AnyElement {
    div()
        .w(px(width))
        .flex_shrink_0()
        .truncate()
        .whitespace_nowrap()
        .text_right()
        .child(value.into())
        .into_any_element()
}

fn rate(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.1}"),
        None => "—".to_string(),
    }
}

fn display_exchange(exchange: &str) -> &str {
    if exchange.is_empty() {
        "(default)"
    } else {
        exchange
    }
}

fn centered_spinner(theme: &gpui_kit::component::Theme, label: &str) -> AnyElement {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .child(Spinner::new().small())
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(label.to_string()),
        )
        .into_any_element()
}

fn centered_message(theme: &gpui_kit::component::Theme, label: &str) -> AnyElement {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(label.to_string()),
        )
        .into_any_element()
}

impl Focusable for QueuePanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<QueuePanelEvent> for QueuePanel {}
impl EventEmitter<PanelEvent> for QueuePanel {}

impl BasePanel for QueuePanel {
    fn panel_name(&self) -> &'static str {
        "QueuePanel"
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
        cx.emit(QueuePanelEvent::Closed(id));
    }
}

impl DockPanel for QueuePanel {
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

impl Render for QueuePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let toolbar = self.render_toolbar(cx);
        let body = self.render_body(cx);
        let status = self.render_status(cx);

        v_flex()
            .id("queue-panel")
            .debug_selector(|| "queue-panel".to_string())
            .key_context("QueuePanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .when_some(
                connection_color::accent_bar(self.profile.color, theme.is_dark()),
                |this, bar| this.child(bar),
            )
            .child(toolbar)
            .child(
                div()
                    .id("queue-body")
                    .debug_selector(|| "queue-body".to_string())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(body),
            )
            .child(status)
    }
}

impl QueuePanel {
    fn render_status(&self, cx: &App) -> AnyElement {
        let theme = cx.theme().clone();
        let mut strip = h_flex()
            .id("queue-status")
            .debug_selector(|| "queue-status".to_string())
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
                ConnectionStatus::Ready => "Ready".to_string(),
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
                    .child(format!("vhost {}", self.vhost)),
            )
            .into_any_element()
    }
}

/// Conservative fallback for peeked XML and YAML payloads without a content type.
fn sniff_structured_payload(payload: &str) -> Option<&'static str> {
    let trimmed = payload.trim();
    if trimmed.starts_with("<?xml") || (trimmed.starts_with('<') && trimmed.ends_with('>')) {
        return Some("html");
    }
    if trimmed.starts_with("---") {
        return Some("yaml");
    }
    let first = trimmed
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))?;
    if first.starts_with('{') || first.starts_with('[') || first.starts_with('<') {
        return None;
    }
    let (key, value) = first.split_once(':')?;
    let key = key.trim();
    let valid_key = !key.is_empty()
        && key.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')
        });
    if valid_key && (value.is_empty() || value.starts_with(' ')) {
        Some("yaml")
    } else {
        None
    }
}

/// Service kinds served by [`QueuePanel`].
pub fn is_queue_kind(kind: ServiceKind) -> bool {
    kind == ServiceKind::RabbitMq
}

#[cfg(test)]
mod tests {
    use super::{display_exchange, is_queue_kind, rate};
    use kestrel_core::ServiceKind;

    #[test]
    fn only_rabbitmq_uses_the_queue_panel() {
        assert!(is_queue_kind(ServiceKind::RabbitMq));
        for kind in ServiceKind::ALL {
            if kind != ServiceKind::RabbitMq {
                assert!(
                    !is_queue_kind(kind),
                    "{kind:?} must not use the queue panel"
                );
            }
        }
    }

    #[test]
    fn rates_and_the_default_exchange_render_readably() {
        assert_eq!(rate(Some(1.5)), "1.5");
        assert_eq!(rate(None), "—");
        assert_eq!(display_exchange(""), "(default)");
        assert_eq!(display_exchange("amq.topic"), "amq.topic");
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
        AuthMethod, ConnectionProfile, ConnectionProvider, CoreResult, Environment, ExchangeInfo,
        PeekedMessage, ProviderFactory, PublishOutcome, PublishRequest, QueueInfo, QueueProvider,
        SecretKey, SecretStore, ServiceKind,
    };
    use uuid::Uuid;

    use super::{QueuePanel, QueuePanelEvent, QueueTab};
    use crate::connections::{ConnectionManager, ConnectionStatus};
    use crate::panels::test_support;
    use crate::session::SavedTab;
    use crate::state::ProfilesModel;

    /// RabbitMQ stand-in with one queue, one exchange and one peeked message.
    struct FakeQueue {
        profile: ConnectionProfile,
        publishes: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ConnectionProvider for FakeQueue {
        fn id(&self) -> Uuid {
            self.profile.id
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::RabbitMq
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

        fn as_queue(self: Arc<Self>) -> Option<Arc<dyn QueueProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl QueueProvider for FakeQueue {
        async fn list_vhosts(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["/".to_string(), "prod".to_string()])
        }

        async fn list_queues(&self, vhost: &str) -> CoreResult<Vec<QueueInfo>> {
            Ok(vec![QueueInfo {
                name: "jobs".to_string(),
                vhost: vhost.to_string(),
                state: "running".to_string(),
                durable: true,
                messages_ready: 3,
                messages_unacked: 1,
                consumers: 2,
                publish_rate: Some(1.5),
                deliver_rate: Some(2.0),
                queue_type: None,
            }])
        }

        async fn list_exchanges(&self, vhost: &str) -> CoreResult<Vec<ExchangeInfo>> {
            Ok(vec![ExchangeInfo {
                name: "amq.direct".to_string(),
                vhost: vhost.to_string(),
                kind: "direct".to_string(),
                durable: true,
                internal: false,
            }])
        }

        async fn peek_messages(
            &self,
            _vhost: &str,
            queue: &str,
            _count: usize,
        ) -> CoreResult<Vec<PeekedMessage>> {
            Ok(vec![PeekedMessage {
                payload: r#"{"id":1,"job":"deploy"}"#.to_string(),
                payload_encoding: "string".to_string(),
                exchange: String::new(),
                routing_key: queue.to_string(),
                redelivered: false,
                properties: vec![("content_type".to_string(), "application/json".to_string())],
            }])
        }

        async fn publish_message(
            &self,
            _vhost: &str,
            _exchange: &str,
            _request: PublishRequest,
        ) -> CoreResult<PublishOutcome> {
            self.publishes.fetch_add(1, Ordering::SeqCst);
            Ok(PublishOutcome { routed: true })
        }
    }

    struct FakeQueueFactory {
        publishes: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ProviderFactory for FakeQueueFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::RabbitMq
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(FakeQueue {
                profile: profile.clone(),
                publishes: self.publishes.clone(),
            }))
        }
    }

    fn profile() -> ConnectionProfile {
        ConnectionProfile::new(
            "broker",
            ServiceKind::RabbitMq,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "guest".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        )
    }

    fn build_panel(
        cx: &mut TestAppContext,
    ) -> (Entity<QueuePanel>, Arc<AtomicUsize>, &mut VisualTestContext) {
        let publishes = Arc::new(AtomicUsize::new(0));
        cx.executor().allow_parking();
        cx.update(|cx| {
            test_support::install_services(
                cx,
                Arc::new(FakeQueueFactory {
                    publishes: publishes.clone(),
                }),
            )
        });

        let captured: Rc<RefCell<Option<Entity<QueuePanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profile = profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| QueuePanel::new(profile, profiles, connections, window, cx));
            capture.borrow_mut().replace(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the queue panel");
        (panel, publishes, vcx)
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
        assert!(ready(cx), "the queue panel did not settle");
    }

    #[gpui_kit::test]
    fn panel_lists_queues_peeks_messages_and_keeps_a_single_toolbar_row(cx: &mut TestAppContext) {
        let (panel, publishes, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.queues.len() == 1)
        });

        vcx.update(|window, cx| window.render_frame(cx));
        let toolbar = vcx
            .debug_bounds("queue-toolbar")
            .expect("the toolbar records its bounds");
        assert!(
            toolbar.size.height <= px(44.),
            "the queue toolbar must stay a single 40px row, got {:?}",
            toolbar.size.height
        );
        assert!(
            vcx.debug_bounds("queue-body").is_some(),
            "the body renders below the toolbar"
        );
        let select = vcx
            .debug_bounds("queue-vhost-select")
            .expect("the virtual host select records its bounds");
        assert!(
            (select.center().y - toolbar.center().y).as_f32().abs() <= 1.0,
            "the virtual host select must be vertically centered in the toolbar"
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_queue("jobs".to_string(), window, cx);
                panel.peek(window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.peeked.len() == 1)
        });

        vcx.update(|window, cx| {
            window.render_frame(cx);
        });
        assert!(
            vcx.debug_bounds("queue-details").is_some(),
            "selecting a queue renders its detail pane"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel
                .publish_routing_key
                .read(cx)
                .value()
                .to_string()),
            "jobs",
            "selecting a queue pre-fills the routing key"
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.toggle_publish(cx);
                panel.publish(window, cx);
            });
        });
        settle(vcx, |_vcx| publishes.load(Ordering::SeqCst) == 1);
        assert!(
            panel.read_with(vcx, |panel, _cx| panel
                .status
                .as_ref()
                .is_some_and(|status| !status.is_error)),
            "a routed publish reports success"
        );
    }

    #[gpui_kit::test]
    fn read_only_quorum_queue_blocks_peek(cx: &mut TestAppContext) {
        let (panel, _publishes, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.queues.len() == 1)
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.read_only = true;
                panel.queues[0].queue_type = Some("quorum".to_string());
                panel.select_queue("jobs".to_string(), window, cx);
                assert!(panel.quorum_peek_blocked());
                panel.peek(window, cx);
            });
        });
        assert!(
            panel.read_with(vcx, |panel, _| panel.peeked.is_empty()),
            "a blocked peek must not read messages"
        );
        assert!(
            panel.read_with(vcx, |panel, _| panel
                .status
                .as_ref()
                .is_some_and(|status| status.is_error)),
            "a blocked peek reports a clear explanation"
        );

        vcx.update(|_window, cx| {
            panel.update(cx, |panel, cx| {
                panel.queues[0].queue_type = Some("classic".to_string());
                assert!(!panel.quorum_peek_blocked());
                cx.notify();
            });
        });
    }

    #[gpui_kit::test]
    fn restored_panel_preserves_vhost_and_tab_across_the_first_connect(cx: &mut TestAppContext) {
        let publishes = Arc::new(AtomicUsize::new(0));
        cx.executor().allow_parking();
        cx.update(|cx| {
            test_support::install_services(
                cx,
                Arc::new(FakeQueueFactory {
                    publishes: publishes.clone(),
                }),
            )
        });

        let captured: Rc<RefCell<Option<Entity<QueuePanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profile = profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| {
                QueuePanel::restored(
                    profile,
                    profiles,
                    connections,
                    "prod".to_string(),
                    true,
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
            .expect("the window builds the queue panel");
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
        assert_eq!(panel.read_with(vcx, |panel, _| panel.vhost.clone()), "prod");
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.tab),
            QueueTab::Exchanges
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.saved_tab(cx)),
            SavedTab::Queue {
                connection_id: id,
                vhost: "prod".to_string(),
                exchanges: true
            }
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.set_active(true, window, cx));
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.vhost == "prod" && panel.exchanges.len() == 1 && !panel.loading
            })
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.vhost.clone()),
            "prod",
            "the first connect must preserve the restored virtual host"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.tab),
            QueueTab::Exchanges,
            "the first connect must preserve the restored exchanges tab"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.saved_tab(cx)),
            SavedTab::Queue {
                connection_id: id,
                vhost: "prod".to_string(),
                exchanges: true
            }
        );
    }

    #[gpui_kit::test]
    fn investigate_queue_button_emits_open_copilot(cx: &mut TestAppContext) {
        let (panel, _publishes, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.queues.len() == 1)
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.debug_bounds("queue-investigate-ai").is_none(),
            "the investigation button appears only for a selected queue"
        );

        let events = Rc::new(RefCell::new(Vec::new()));
        let events_for_subscription = events.clone();
        let _subscription = vcx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &QueuePanelEvent, _| {
                events_for_subscription.borrow_mut().push(event.clone());
            })
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_queue("jobs".to_string(), window, cx);
            });
            window.render_frame(cx);
        });
        assert!(vcx.debug_bounds("queue-investigate-ai").is_some());
        let expected_focus = panel.read_with(vcx, |panel, _| panel.agent_focus());
        events.borrow_mut().clear();

        vcx.update(|window, cx| {
            window.click("queue-investigate-ai", cx);
        });
        match events.borrow().as_slice() {
            [QueuePanelEvent::OpenCopilot { focus, prompt }] => {
                assert_eq!(focus, &expected_focus);
                assert_eq!(
                    prompt,
                    "Investigate why this queue is backing up or not being consumed. Check queue state, consumers, bindings, Kubernetes workloads/logs, and recent deploys."
                );
            }
            other => panic!("expected one OpenCopilot event, got {other:?}"),
        }
    }
}
