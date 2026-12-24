//! Read-only YAML / Describe viewer for one cluster resource.
//!
//! The panel does not know which backend produced the resource: it loads a
//! [`ResourceDetail`] through the [`ResourceProvider`] capability of the connection session, so
//! Kubernetes and any future cluster provider share the same viewer. Refreshing re-fetches the
//! detail without rebuilding the tab, and every stale response is dropped by a generation guard.

use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel as DockPanel, PanelEvent};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    AgentFocus, ConnectionColor, ResourceDetail, ResourceProvider, ResourceRef, ServiceKind,
};
use uuid::Uuid;

use crate::connection_color;
use crate::connections::Loadable;
use crate::icons::service_brand_icon;
use crate::motion::status_dot;
use crate::runtime;
use crate::syntax::highlight_text;

/// Height of the compact single-row toolbar.
const TOOLBAR_HEIGHT: Pixels = px(40.);

/// The two read-only representations of a resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceTab {
    /// YAML manifest.
    Yaml,
    /// `kubectl describe`-style text.
    Describe,
}

impl ResourceTab {
    /// Label of the tab button.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Yaml => "YAML",
            Self::Describe => "Describe",
        }
    }

    /// Body of the loaded detail this tab shows.
    pub fn content<'a>(&self, detail: &'a ResourceDetail) -> &'a str {
        match self {
            Self::Yaml => &detail.yaml,
            Self::Describe => &detail.describe,
        }
    }
}

/// A short-lived message shown next to the toolbar buttons after copying.
struct Notice {
    text: SharedString,
}

/// Events raised by [`ResourcePanel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourcePanelEvent {
    /// The user asked the AI Copilot to diagnose this resource.
    OpenCopilot {
        /// Resource context to pass to the Copilot.
        focus: AgentFocus,
        /// Prefilled or immediately launched prompt.
        prompt: String,
    },
    /// The user asked to open an interactive terminal scoped to this resource.
    OpenTerminal {
        /// Connection the terminal belongs to.
        connection_id: Uuid,
        /// Namespace override (a Namespace resource's own name, or the resource's namespace).
        namespace: Option<String>,
    },
}

/// A dockable YAML / Describe viewer bound to one resource reference.
pub struct ResourcePanel {
    connection_id: Uuid,
    provider: Arc<dyn ResourceProvider>,
    reference: ResourceRef,
    connection_color: Option<ConnectionColor>,
    title: SharedString,
    tab: ResourceTab,
    detail: Loadable<ResourceDetail>,
    generation: u64,
    /// In-flight load; replacing it (refresh) or dropping the panel cancels the request.
    load_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    notice: Option<Notice>,
}

impl ResourcePanel {
    /// Builds the panel and starts loading the resource detail.
    pub fn new(
        connection_id: Uuid,
        provider: Arc<dyn ResourceProvider>,
        reference: ResourceRef,
        connection_color: Option<ConnectionColor>,
        cx: &mut Context<Self>,
    ) -> Self {
        let title = SharedString::from(format!(
            "{} · {}",
            reference.kind.label(),
            qualified_name(&reference)
        ));
        let mut this = Self {
            connection_id,
            provider,
            reference,
            connection_color,
            title,
            tab: ResourceTab::Yaml,
            detail: Loadable::NotLoaded,
            generation: 0,
            load_task: None,
            focus_handle: cx.focus_handle(),
            notice: None,
        };
        this.refresh(cx);
        this
    }

    /// Connection the resource belongs to.
    pub fn connection_id(&self) -> Uuid {
        self.connection_id
    }

    /// Resource the panel renders.
    pub fn reference(&self) -> &ResourceRef {
        &self.reference
    }

    /// Focus context for the AI Copilot.
    pub fn agent_focus(&self) -> AgentFocus {
        AgentFocus::Resource {
            connection: self.connection_id,
            kind: Some(self.reference.kind.label().to_string()),
            namespace: self.reference.namespace.clone(),
            name: Some(self.reference.name.clone()),
        }
    }

    /// Updates the color tag shown in the tab and panel header when the profile is edited.
    pub fn set_connection_color(&mut self, color: Option<ConnectionColor>, cx: &mut Context<Self>) {
        if self.connection_color == color {
            return;
        }
        self.connection_color = color;
        cx.notify();
    }

    /// Currently selected representation.
    pub fn tab(&self) -> ResourceTab {
        self.tab
    }

    /// Namespace a terminal opened from this resource should use.
    pub fn terminal_namespace(&self) -> Option<String> {
        if self.reference.kind == kestrel_core::ResourceKind::Namespace {
            Some(self.reference.name.clone())
        } else {
            self.reference.namespace.clone()
        }
    }

    /// Loads the YAML and describe text again.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.detail = Loadable::Loading;
        self.notice = None;
        cx.notify();

        let provider = self.provider.clone();
        let reference = self.reference.clone();
        let task = runtime::spawn_io(cx, async move { provider.inspect(&reference).await });
        // Storing the task cancels a request that is still running when the panel refreshes or
        // closes; the generation guard additionally drops any result that raced the replacement.
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation || !matches!(this.detail, Loadable::Loading) {
                    return;
                }
                this.detail = match result {
                    Ok(detail) => Loadable::Loaded(detail, std::time::Instant::now()),
                    Err(err) => Loadable::Failed(err.to_string()),
                };
                cx.notify();
            });
        }));
    }

    /// Switches between YAML and describe.
    fn select_tab(&mut self, tab: ResourceTab, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.notice = None;
        cx.notify();
    }

    /// Copies the body of the selected tab.
    fn copy(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.detail.data() else {
            return;
        };
        let text = self.tab.content(detail).to_string();
        if text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.notice = Some(Notice {
            text: SharedString::from("Copied to clipboard"),
        });
        cx.notify();
    }

    /// The tab button of one representation.
    fn tab_button(&self, tab: ResourceTab, cx: &mut Context<Self>) -> Button {
        let selected = self.tab == tab;
        let selector = format!("resource-tab-{}", tab.label().to_lowercase());
        Button::new(format!("resource-tab-{}", tab.label().to_lowercase()))
            .small()
            .label(tab.label())
            .when(selected, |this| this.primary())
            .when(!selected, |this| this.ghost())
            .debug_selector(move || selector.clone())
            .on_click(cx.listener(move |this, _, _, cx| this.select_tab(tab, cx)))
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (loaded, is_loading) = (self.detail.data().is_some(), self.detail.is_loading());

        let toolbar_bg = self
            .connection_color
            .map(|color| connection_color::toolbar_tint(color, theme.is_dark()))
            .unwrap_or_else(|| theme.secondary.opacity(0.5));
        h_flex()
            .id("resource-toolbar")
            .debug_selector(|| "resource-toolbar".to_string())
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
            .child(self.tab_button(ResourceTab::Yaml, cx))
            .child(self.tab_button(ResourceTab::Describe, cx))
            .child(div().flex_1().min_w_0())
            .when_some(self.notice.as_ref(), |this, notice| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(notice.text.clone()),
                )
            })
            .when(self.provider.kind() == ServiceKind::Kubernetes, |this| {
                this.child(
                    Button::new("resource-terminal")
                        .ghost()
                        .xsmall()
                        .icon(crate::icons::Lucide::SquareTerminal)
                        .label("Terminal")
                        .tooltip("Open a terminal in this namespace")
                        .debug_selector(|| "resource-terminal".to_string())
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.emit(ResourcePanelEvent::OpenTerminal {
                                connection_id: this.connection_id,
                                namespace: this.terminal_namespace(),
                            });
                        })),
                )
            })
            .child(
                Button::new("resource-diagnose-ai")
                    .ghost()
                    .xsmall()
                    .icon(crate::icons::Lucide::Sparkles)
                    .label("Diagnose")
                    .tooltip("Diagnose this resource with Copilot")
                    .debug_selector(|| "resource-diagnose-ai".to_string())
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.emit(ResourcePanelEvent::OpenCopilot {
                            focus: this.agent_focus(),
                            prompt: "Diagnose this Kubernetes resource. Check its status, restart/termination reasons, and recent/previous logs.".to_string(),
                        });
                    })),
            )
            .child(
                Button::new("resource-refresh")
                    .ghost()
                    .xsmall()
                    .icon(crate::icons::Lucide::RefreshCw)
                    .tooltip("Reload the YAML and describe text")
                    .accessibility_label("Refresh resource")
                    .debug_selector(|| "resource-refresh".to_string())
                    .loading(is_loading)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child(
                Button::new("resource-copy")
                    .ghost()
                    .xsmall()
                    .icon(crate::icons::Lucide::Copy)
                    .tooltip("Copy the selected view")
                    .accessibility_label("Copy resource")
                    .debug_selector(|| "resource-copy".to_string())
                    .disabled(!loaded)
                    .on_click(cx.listener(|this, _, _, cx| this.copy(cx))),
            )
            .into_any_element()
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        match &self.detail {
            Loadable::NotLoaded | Loadable::Loading => v_flex()
                .id("resource-loading")
                .debug_selector(|| "resource-loading".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Spinner::new().small())
                .child(
                    div()
                        .max_w(px(640.))
                        .min_w_0()
                        .px_4()
                        .text_center()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(format!("Loading {}…", qualified_name(&self.reference))),
                )
                .into_any_element(),
            Loadable::Failed(message) => v_flex()
                .id("resource-error")
                .debug_selector(|| "resource-error".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_3()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(status_dot(theme.danger))
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(theme.danger)
                                .child("Could not load the resource"),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .max_w(px(560.))
                        .min_w_0()
                        .px_4()
                        .text_center()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(message.clone()),
                )
                .child(
                    Button::new("resource-retry")
                        .small()
                        .label("Retry")
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                )
                .into_any_element(),
            Loadable::Loaded(detail, _) => {
                let text = self.tab.content(detail);
                let mut content = v_flex()
                    .id("resource-content")
                    .debug_selector(|| "resource-content".to_string())
                    .min_w_full()
                    .p_3()
                    .gap(px(1.))
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .text_color(theme.foreground);
                if self.tab == ResourceTab::Yaml {
                    content = content.child(
                        div()
                            .min_h(px(16.))
                            .whitespace_nowrap()
                            .child(highlight_text(text, "yaml", &theme)),
                    );
                } else {
                    for line in text.lines() {
                        content = content.child(
                            div()
                                .min_h(px(16.))
                                .whitespace_nowrap()
                                .child(line.to_string()),
                        );
                    }
                }
                div()
                    .id("resource-body-scroll")
                    .debug_selector(|| "resource-body-scroll".to_string())
                    .size_full()
                    .overflow_scroll()
                    .child(content)
                    .into_any_element()
            }
        }
    }
}

impl Focusable for ResourcePanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ResourcePanelEvent> for ResourcePanel {}
impl EventEmitter<PanelEvent> for ResourcePanel {}

impl BasePanel for ResourcePanel {
    fn panel_name(&self) -> &'static str {
        "ResourcePanel"
    }
}

impl DockPanel for ResourcePanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(self.title.clone())
    }

    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .gap_2()
            .items_center()
            .child(service_brand_icon(self.provider.kind(), px(16.)))
            .when_some(self.connection_color, |this, color| {
                this.child(connection_color::swatch(color, theme.is_dark()))
            })
            .child(self.title.clone())
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(self.tab.label()),
            )
    }
}

impl Render for ResourcePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let toolbar = self.render_toolbar(cx);
        let body = self.render_body(cx);

        v_flex()
            .id("resource-panel")
            .debug_selector(|| "resource-panel".to_string())
            .key_context("ResourcePanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .when_some(
                connection_color::accent_bar(self.connection_color, theme.is_dark()),
                |this, bar| this.child(bar),
            )
            .child(toolbar)
            .child(
                div()
                    .id("resource-body")
                    .debug_selector(|| "resource-body".to_string())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(body),
            )
    }
}

/// `namespace/name` for namespaced resources, `name` otherwise.
fn qualified_name(reference: &ResourceRef) -> String {
    match &reference.namespace {
        Some(namespace) => format!("{namespace}/{}", reference.name),
        None => reference.name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use gpui_kit::AppContext as _;
    use gpui_kit::component::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{Entity, TestAppContext, VisualTestContext, px};
    use kestrel_core::{
        ConnectionProvider, CoreResult, ResourceDetail, ResourceKind, ResourceProvider,
        ResourceRef, ServiceKind,
    };
    use uuid::Uuid;

    use super::{ResourcePanel, ResourcePanelEvent, ResourceTab};
    use crate::runtime::TokioRuntime;

    struct FakeResources {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ConnectionProvider for FakeResources {
        fn id(&self) -> Uuid {
            Uuid::nil()
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::Kubernetes
        }

        fn read_only(&self) -> bool {
            true
        }

        async fn test_connection(&self) -> CoreResult<()> {
            Ok(())
        }

        async fn disconnect(&self) -> CoreResult<()> {
            Ok(())
        }
    }

    #[async_trait]
    impl ResourceProvider for FakeResources {
        fn root_kinds(&self) -> &[ResourceKind] {
            &[ResourceKind::Namespace]
        }

        fn child_kinds(&self, _parent: &ResourceKind) -> &[ResourceKind] {
            &[]
        }

        async fn list(
            &self,
            _kind: &ResourceKind,
            _namespace: Option<&str>,
        ) -> CoreResult<Vec<kestrel_core::ResourceSummary>> {
            Ok(Vec::new())
        }

        async fn inspect(&self, reference: &ResourceRef) -> CoreResult<ResourceDetail> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ResourceDetail {
                yaml: format!(
                    "apiVersion: v1\nkind: Pod\nmetadata:\n  name: {}\n",
                    reference.name
                ),
                describe: format!(
                    "Name: {}\nNamespace: payments\nStatus: Running\n",
                    reference.name
                ),
            })
        }
    }

    fn install_runtime(cx: &mut gpui_kit::App) {
        gpui_kit::init(cx);
        cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
    }

    fn build_panel(
        cx: &mut TestAppContext,
    ) -> (
        Entity<ResourcePanel>,
        Arc<FakeResources>,
        &mut VisualTestContext,
    ) {
        cx.executor().allow_parking();
        cx.update(install_runtime);

        let provider = Arc::new(FakeResources {
            calls: AtomicUsize::new(0),
        });
        let provider_for_panel = provider.clone();
        let captured = std::rc::Rc::new(std::cell::RefCell::new(None));
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let reference = ResourceRef {
                kind: ResourceKind::Pod,
                namespace: Some("payments".to_string()),
                name: "api-7d9f8c-x2k9p".to_string(),
            };
            let panel = cx.new(|cx| {
                ResourcePanel::new(Uuid::nil(), provider_for_panel.clone(), reference, None, cx)
            });
            capture.borrow_mut().replace(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the resource panel");
        (panel, provider, vcx)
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
        assert!(ready(cx), "the resource load did not settle");
    }

    #[gpui_kit::test]
    fn loads_yaml_and_switches_to_describe(cx: &mut TestAppContext) {
        let (panel, provider, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.detail.data().is_some())
        });
        vcx.update(|window, cx| window.render_frame(cx));

        let toolbar = vcx
            .debug_bounds("resource-toolbar")
            .expect("the toolbar records its bounds");
        assert!(
            toolbar.size.height <= px(44.),
            "the toolbar must stay a single 40px row, got {:?}",
            toolbar.size.height
        );
        assert!(
            vcx.debug_bounds("resource-content").is_some(),
            "the YAML body renders"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.tab),
            ResourceTab::Yaml
        );

        vcx.update(|window, cx| window.click("resource-tab-describe", cx));
        vcx.run_until_parked();
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.tab),
            ResourceTab::Describe
        );
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);

        vcx.update(|window, cx| window.click("resource-refresh", cx));
        settle(vcx, |vcx| {
            provider.calls.load(Ordering::SeqCst) == 2
                && panel.read_with(vcx, |panel, _| panel.detail.data().is_some())
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.tab),
            ResourceTab::Describe,
            "refreshing keeps the selected representation"
        );
    }

    #[gpui_kit::test]
    fn error_state_offers_a_retry(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(install_runtime);

        let captured = std::rc::Rc::new(std::cell::RefCell::new(None));
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let provider = Arc::new(FailingResources);
            let reference = ResourceRef {
                kind: ResourceKind::Pod,
                namespace: Some("payments".to_string()),
                name: "broken".to_string(),
            };
            let panel = cx.new(|cx| ResourcePanel::new(Uuid::nil(), provider, reference, None, cx));
            capture.borrow_mut().replace(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured.borrow_mut().take().expect("panel");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.detail.error().is_some())
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("resource-error").is_some());
    }

    struct FailingResources;

    #[async_trait]
    impl ConnectionProvider for FailingResources {
        fn id(&self) -> Uuid {
            Uuid::nil()
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::Kubernetes
        }

        fn read_only(&self) -> bool {
            true
        }

        async fn test_connection(&self) -> CoreResult<()> {
            Ok(())
        }

        async fn disconnect(&self) -> CoreResult<()> {
            Ok(())
        }
    }

    #[async_trait]
    impl ResourceProvider for FailingResources {
        fn root_kinds(&self) -> &[ResourceKind] {
            &[ResourceKind::Namespace]
        }

        fn child_kinds(&self, _parent: &ResourceKind) -> &[ResourceKind] {
            &[]
        }

        async fn list(
            &self,
            _kind: &ResourceKind,
            _namespace: Option<&str>,
        ) -> CoreResult<Vec<kestrel_core::ResourceSummary>> {
            Ok(Vec::new())
        }

        async fn inspect(&self, _reference: &ResourceRef) -> CoreResult<ResourceDetail> {
            Err(kestrel_core::CoreError::Connection(
                "the API server rejected the request".to_string(),
            ))
        }
    }

    #[gpui_kit::test]
    fn terminal_button_emits_open_terminal_with_resource_namespace(cx: &mut TestAppContext) {
        let (panel, _provider, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.detail.data().is_some())
        });
        let events = Rc::new(RefCell::new(Vec::new()));
        let events_for_subscription = events.clone();
        let _subscription = vcx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &ResourcePanelEvent, _| {
                events_for_subscription.borrow_mut().push(event.clone());
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.debug_bounds("resource-terminal").is_some(),
            "Kubernetes resources show the Terminal toolbar button"
        );
        vcx.update(|window, cx| window.click("resource-terminal", cx));
        match events.borrow().as_slice() {
            [
                ResourcePanelEvent::OpenTerminal {
                    connection_id,
                    namespace,
                },
            ] => {
                assert_eq!(*connection_id, Uuid::nil());
                assert_eq!(namespace.as_deref(), Some("payments"));
            }
            other => panic!("expected one OpenTerminal event, got {other:?}"),
        }
    }

    #[gpui_kit::test]
    fn diagnose_button_emits_open_copilot(cx: &mut TestAppContext) {
        let (panel, _provider, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.detail.data().is_some())
        });
        let events = Rc::new(RefCell::new(Vec::new()));
        let events_for_subscription = events.clone();
        let _subscription = vcx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &ResourcePanelEvent, _| {
                events_for_subscription.borrow_mut().push(event.clone());
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("resource-diagnose-ai").is_some());
        let expected_focus = panel.read_with(vcx, |panel, _| panel.agent_focus());

        vcx.update(|window, cx| {
            window.click("resource-diagnose-ai", cx);
        });
        match events.borrow().as_slice() {
            [ResourcePanelEvent::OpenCopilot { focus, prompt }] => {
                assert_eq!(focus, &expected_focus);
                assert_eq!(
                    prompt,
                    "Diagnose this Kubernetes resource. Check its status, restart/termination reasons, and recent/previous logs."
                );
            }
            other => panic!("expected one OpenCopilot event, got {other:?}"),
        }
    }
}
