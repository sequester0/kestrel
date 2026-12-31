//! Read-only topic, partition and record browser.
use crate::{
    connections::{ConnectionEvent, ConnectionManager, ConnectionStatus},
    icons::service_brand_icon,
    runtime,
    session::SavedTab,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _,
    button::Button,
    dock::{BasePanel, Panel as DockPanel, PanelEvent},
    h_flex,
    input::{Input, InputState},
    select::{Select, SelectEvent, SelectState},
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{ConnectionProfile, KafkaPage, KafkaPartition, KafkaRecord, KafkaSeek};
use uuid::Uuid;

pub enum KafkaPanelEvent {
    Closed(Uuid),
    SessionChanged,
}

pub struct KafkaPanel {
    profile: ConnectionProfile,
    connections: Entity<ConnectionManager>,
    focus: FocusHandle,
    topics: Entity<SelectState<Vec<SharedString>>>,
    topic_names: Vec<String>,
    partitions: Vec<KafkaPartition>,
    topic: Option<String>,
    partition: Option<i32>,
    seek: Entity<InputState>,
    page: Option<KafkaPage>,
    selected: usize,
    preview: Option<RecordPreview>,
    status: String,
    task: Option<Task<()>>,
    needs_connect: bool,
    _subscriptions: Vec<Subscription>,
}

impl KafkaPanel {
    pub fn new(
        profile: ConnectionProfile,
        connections: Entity<ConnectionManager>,
        restore: Option<(Option<String>, Option<i32>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let topics = cx.new(|cx| SelectState::new(Vec::<SharedString>::new(), None, window, cx));
        let seek = cx.new(|cx| InputState::new(window, cx).placeholder("Offset or Unix ms"));
        let id = profile.id;
        connections.update(cx, |manager, _| manager.add_lease(id));
        let subscriptions = vec![
            cx.subscribe_in(
                &topics,
                window,
                |this, _, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                    if let SelectEvent::Confirm(Some(name)) = event {
                        this.focus_topic(name.to_string(), window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &connections,
                window,
                |this, _, event: &ConnectionEvent, window, cx| {
                    if let ConnectionEvent::StateChanged(changed) = event
                        && *changed == this.profile.id
                    {
                        this.refresh(window, cx);
                    }
                },
            ),
        ];
        let needs_connect = restore.is_some();
        let (topic, partition) = restore.unwrap_or_default();
        let mut panel = Self {
            profile,
            connections,
            focus: cx.focus_handle(),
            topics,
            topic_names: Vec::new(),
            partitions: Vec::new(),
            topic,
            partition,
            seek,
            page: None,
            selected: 0,
            preview: None,
            status: String::new(),
            task: None,
            needs_connect,
            _subscriptions: subscriptions,
        };
        if !needs_connect {
            panel.connect(window, cx);
        }
        panel
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.needs_connect = false;
        self.connections.update(cx, |manager, cx| {
            manager.ensure_connected(self.profile.id, cx)
        });
        self.refresh(window, cx);
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.task = None;
        self.page = None;
        self.preview = None;
        self.partitions.clear();
        self.status = match self.connections.read(cx).status(self.profile.id) {
            ConnectionStatus::Failed(msg) => msg,
            ConnectionStatus::Ready => "Loading topics…".into(),
            _ => "Connecting…".into(),
        };
        cx.notify();
        let Some(provider) = self.connections.read(cx).kafka(self.profile.id) else {
            return;
        };
        let task = runtime::spawn_read(cx, async move { provider.list_topics().await });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.task = None;
                match result {
                    Ok(names) => {
                        let index = names
                            .iter()
                            .position(|name| Some(name) == this.topic.as_ref());
                        let items = names.iter().cloned().map(SharedString::from).collect();
                        this.topics.update(cx, |select, cx| {
                            select.set_items(items, window, cx);
                            select.set_selected_index(index.map(IndexPath::new), window, cx);
                        });
                        this.topic_names = names;
                        if let Some(name) = this.topic.clone() {
                            this.load_partitions(name, window, cx);
                        } else {
                            this.status = if this.topic_names.is_empty() {
                                "No topics available".into()
                            } else {
                                "Select a topic".into()
                            };
                        }
                    }
                    Err(err) => this.status = err.to_string(),
                }
                cx.notify();
            });
        }));
    }

    pub fn focus_topic(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.topic.as_ref() != Some(&name) {
            self.partition = None;
            self.topic = Some(name.clone());
            cx.emit(KafkaPanelEvent::SessionChanged);
        }
        if self.connections.read(cx).kafka(self.profile.id).is_none() {
            return;
        }
        let index = self.topic_names.iter().position(|topic| *topic == name);
        self.topics.update(cx, |select, cx| {
            select.set_selected_index(index.map(IndexPath::new), window, cx)
        });
        self.load_partitions(name, window, cx);
    }

    fn load_partitions(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider) = self.connections.read(cx).kafka(self.profile.id) else {
            return;
        };
        self.page = None;
        self.preview = None;
        self.partitions.clear();
        self.status = "Loading partitions…".into();
        let task = runtime::spawn_read(cx, async move { provider.partitions(&name).await });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.task = None;
                match result {
                    Ok(partitions) => {
                        this.partitions = partitions;
                        let id = this
                            .partition
                            .filter(|id| this.partitions.iter().any(|p| p.id == *id))
                            .or_else(|| this.partitions.first().map(|p| p.id));
                        if let Some(id) = id {
                            this.select_partition(id, window, cx);
                        } else {
                            this.status = "No partitions available".into();
                        }
                    }
                    Err(err) => this.status = err.to_string(),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn select_partition(&mut self, id: i32, window: &mut Window, cx: &mut Context<Self>) {
        self.partition = Some(id);
        cx.emit(KafkaPanelEvent::SessionChanged);
        self.read(KafkaSeek::Latest, window, cx);
    }

    fn read(&mut self, seek: KafkaSeek, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(provider), Some(topic), Some(id)) = (
            self.connections.read(cx).kafka(self.profile.id),
            self.topic.clone(),
            self.partition,
        ) else {
            return;
        };
        self.page = None;
        self.preview = None;
        self.status = "Loading records…".into();
        self.selected = 0;
        let task = runtime::spawn_read(cx, async move { provider.records(&topic, id, seek).await });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.task = None;
                match result {
                    Ok(page) => {
                        this.status = if page.records.is_empty() {
                            "No records at this position".into()
                        } else {
                            format!(
                                "{} records · offsets {}–{}{}",
                                page.records.len(),
                                page.records[0].offset,
                                page.records.last().map_or(0, |r| r.offset),
                                if page.truncated {
                                    " · read limit reached"
                                } else {
                                    ""
                                }
                            )
                        };
                        this.page = Some(page);
                        this.select_record(0);
                    }
                    Err(err) => this.status = err.to_string(),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn select_record(&mut self, index: usize) {
        self.selected = index;
        self.preview = self
            .page
            .as_ref()
            .and_then(|page| page.records.get(index))
            .map(RecordPreview::new);
    }

    fn seek(&mut self, time: bool, window: &mut Window, cx: &mut Context<Self>) {
        match self.seek.read(cx).value().trim().parse::<i64>() {
            Ok(n) if n >= 0 => self.read(
                if time {
                    KafkaSeek::TimestampMillis(n)
                } else {
                    KafkaSeek::Offset(n)
                },
                window,
                cx,
            ),
            _ => {
                self.status = "Enter a nonnegative offset or Unix timestamp in milliseconds".into();
                cx.notify();
            }
        }
    }

    pub fn saved_tab(&self, _: &App) -> SavedTab {
        SavedTab::Kafka {
            connection_id: self.profile.id,
            topic: self.topic.clone(),
            partition: self.partition,
        }
    }

    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    pub fn set_profile(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        self.profile = profile;
        cx.notify();
    }

    pub fn mark_missing(&mut self, cx: &mut Context<Self>) {
        self.task = None;
        self.page = None;
        self.preview = None;
        self.partitions.clear();
        cx.notify();
    }
}

impl Focusable for KafkaPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl EventEmitter<KafkaPanelEvent> for KafkaPanel {}
impl EventEmitter<PanelEvent> for KafkaPanel {}
impl BasePanel for KafkaPanel {
    fn panel_name(&self) -> &'static str {
        "KafkaPanel"
    }
    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active && self.needs_connect {
            self.connect(window, cx);
        }
    }
    fn on_removed(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.mark_missing(cx);
        let id = self.profile.id;
        self.connections.update(cx, |m, _| m.release_lease(id));
        cx.emit(KafkaPanelEvent::Closed(id));
    }
}

impl DockPanel for KafkaPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(self.profile.name.clone().into())
    }
    fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .gap_2()
            .items_center()
            .child(service_brand_icon(self.profile.kind, px(16.)))
            .child(self.profile.name.clone())
    }
}

fn preview(bytes: Option<&[u8]>) -> String {
    let Some(bytes) = bytes else {
        return "null".into();
    };
    if bytes.is_empty() {
        return "(empty)".into();
    }
    let limit = bytes.len().min(256 * 1024);
    let mut text = match std::str::from_utf8(bytes) {
        Ok(s) => {
            crate::syntax::format_preview_body(Some("json"), &s[..s.floor_char_boundary(limit)])
        }
        Err(_) => kestrel_core::hex_bytes(&bytes[..limit]),
    };
    if bytes.len() > limit {
        text.push_str(&format!("\n… {} bytes total", bytes.len()));
    }
    text
}

struct RecordPreview {
    offset: i64,
    timestamp_ms: i64,
    key: SharedString,
    headers: Vec<SharedString>,
    value: SharedString,
}

impl RecordPreview {
    fn new(record: &KafkaRecord) -> Self {
        Self {
            offset: record.offset,
            timestamp_ms: record.timestamp_ms,
            key: preview(record.key.as_deref()).into(),
            value: preview(record.value.as_deref()).into(),
            headers: record
                .headers
                .iter()
                .map(|(name, data)| format!("{name}  {}", preview(data.as_deref())).into())
                .collect(),
        }
    }
}

fn details(record: &RecordPreview, cx: &App) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    let mut body = v_flex()
        .gap_3()
        .p_3()
        .min_w_0()
        .text_sm()
        .child(format!(
            "Offset {} · Unix ms {}",
            record.offset, record.timestamp_ms
        ))
        .child(div().text_color(muted).child("Key"))
        .child(div().whitespace_normal().child(record.key.clone()));
    if !record.headers.is_empty() {
        body = body.child(div().text_color(muted).child("Headers"));
        for header in &record.headers {
            body = body.child(div().whitespace_normal().child(header.clone()));
        }
    }
    body.child(div().text_color(muted).child("Value"))
        .child(div().whitespace_normal().child(record.value.clone()))
        .into_any_element()
}

impl Render for KafkaPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let next = self.page.as_ref().and_then(|page| page.next_offset);
        let ready = self.partition.is_some() && !self.partitions.is_empty() && self.task.is_none();
        let toolbar = h_flex()
            .debug_selector(|| "kafka-toolbar".to_string())
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .p_2()
            .gap_2()
            .flex_wrap()
            .items_center()
            .child(
                h_flex()
                    .w(px(230.))
                    .h(px(24.))
                    .flex_shrink_0()
                    .items_center()
                    .child(
                        Select::new(&self.topics)
                            .small()
                            .w_full()
                            .menu_width(px(300.))
                            .accessibility_label("Topic"),
                    ),
            )
            .child(
                h_flex()
                    .debug_selector(|| "kafka-refresh".to_string())
                    .child(
                        Button::new("refresh")
                            .small()
                            .outline()
                            .label("Refresh")
                            .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
                    ),
            )
            .child(
                Button::new("latest")
                    .small()
                    .outline()
                    .label("Latest 100")
                    .disabled(!ready)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.read(KafkaSeek::Latest, window, cx)),
                    ),
            )
            .child(
                h_flex()
                    .w(px(160.))
                    .h(px(24.))
                    .flex_shrink_0()
                    .items_center()
                    .child(Input::new(&self.seek).small().w_full()),
            )
            .child(
                Button::new("offset")
                    .small()
                    .outline()
                    .label("Go to offset")
                    .disabled(!ready)
                    .on_click(cx.listener(|this, _, window, cx| this.seek(false, window, cx))),
            )
            .child(
                Button::new("timestamp")
                    .small()
                    .outline()
                    .label("Go to time")
                    .disabled(!ready)
                    .on_click(cx.listener(|this, _, window, cx| this.seek(true, window, cx))),
            )
            .child(
                h_flex().debug_selector(|| "kafka-next".to_string()).child(
                    Button::new("next")
                        .small()
                        .outline()
                        .label("Next page")
                        .disabled(next.is_none())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(offset) = next {
                                this.read(KafkaSeek::Offset(offset), window, cx);
                            }
                        })),
                ),
            );
        let partitions =
            div()
                .id("kafka-partitions")
                .w(px(220.))
                .flex_shrink_0()
                .h_full()
                .overflow_y_scroll()
                .border_r_1()
                .border_color(theme.border)
                .child(div().p_2().text_sm().font_semibold().child("Partitions"))
                .children(self.partitions.iter().map(|p| {
                    let id = p.id;
                    let replicas = p
                        .replicas
                        .iter()
                        .map(i32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    v_flex()
                        .id(("partition", id as usize))
                        .p_2()
                        .gap_1()
                        .cursor_pointer()
                        .text_sm()
                        .when(self.partition == Some(id), |row| row.bg(theme.muted))
                        .child(format!("Partition {id}"))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("Leader {} · Replicas {replicas}", p.leader)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("Earliest {} · End {}", p.earliest, p.latest)),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_partition(id, window, cx)
                        }))
                }));
        let records = div()
            .id("kafka-records")
            .w(px(190.))
            .flex_shrink_0()
            .h_full()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(theme.border)
            .child(div().p_2().text_sm().font_semibold().child("Records"))
            .children(
                self.page
                    .iter()
                    .flat_map(|p| p.records.iter())
                    .enumerate()
                    .map(|(index, r)| {
                        v_flex()
                            .id(("record", index))
                            .p_2()
                            .cursor_pointer()
                            .text_sm()
                            .when(self.selected == index, |row| row.bg(theme.muted))
                            .child(format!("Offset {}", r.offset))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(r.timestamp_ms.to_string()),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_record(index);
                                cx.notify();
                            }))
                    }),
            );
        v_flex()
            .id("kafka-panel")
            .track_focus(&self.focus)
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(toolbar)
            .child(
                h_flex()
                    .debug_selector(|| "kafka-body".to_string())
                    .min_h_0()
                    .flex_1()
                    .w_full()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(partitions)
                    .child(records)
                    .child(
                        div()
                            .id("kafka-details")
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_y_scroll()
                            .when_some(self.preview.as_ref(), |view, r| view.child(details(r, cx))),
                    ),
            )
            .child(
                div()
                    .p_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_sm()
                    .child(self.status.clone()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::KafkaPanel;
    use crate::connections::ConnectionManager;
    use crate::state::ProfilesModel;
    use gpui_kit::{AppContext as _, TestAppContext, px, size};
    use gpui_kit::{component::Root, test::TestWindowExt as _};
    use kestrel_core::ConnectionProfile;
    use kestrel_core::{AuthMethod, Environment, ServiceKind};

    #[test]
    fn preview_truncates_at_a_utf8_boundary_and_preserves_binary_values() {
        let mut bytes = vec![b'a'; 256 * 1024 - 1];
        bytes.extend_from_slice("€".as_bytes());
        let text = super::preview(Some(&bytes));
        assert!(text.starts_with('a'));
        assert!(text.ends_with("… 262146 bytes total"));
        assert_eq!(super::preview(Some(&[255])), "\\xff");
    }

    #[gpui_kit::test]
    fn toolbar_keeps_controls_above_the_body_when_wrapped(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let (_, view) = cx.add_window_view(|window, cx| {
            let profile = ConnectionProfile::new(
                "Local",
                ServiceKind::Kafka,
                Environment::Dev,
                "localhost",
                AuthMethod::Kafka {
                    settings: Box::default(),
                },
            );
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles));
            let panel =
                cx.new(|cx| KafkaPanel::new(profile, connections, Some((None, None)), window, cx));
            Root::new(panel, window, cx)
        });
        for width in [1200., 620.] {
            view.simulate_resize(size(px(width), px(600.)));
            view.update(|window, cx| window.render_frame(cx));
            let toolbar = view.debug_bounds("kafka-toolbar").unwrap();
            let refresh = view.debug_bounds("kafka-refresh").unwrap();
            let body = view.debug_bounds("kafka-body").unwrap();
            assert!(
                refresh.bottom() <= toolbar.bottom(),
                "{refresh:?} outside {toolbar:?}"
            );
            let next = view.debug_bounds("kafka-next").unwrap();
            assert!(
                next.bottom() <= toolbar.bottom(),
                "{next:?} outside {toolbar:?}"
            );
            assert!(toolbar.bottom() <= body.top());
        }
    }
}
