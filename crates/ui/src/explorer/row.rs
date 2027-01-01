//! Row rendering for the unified object explorer.
//!
//! Every visible row is a fixed-height, self-contained element. Hover actions and the context
//! menu share one action model, so a row always offers the same commands whichever way it is
//! used. Rendering never mutates the explorer: every command re-enters through the entity.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, Theme, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    AdminObject, AdminObjectKind, DiagramScope, Environment, ForeignKey, LinkedServerInfo,
    ObjectIndex, PrincipalInfo, ResourceKind, ResourceRef, ResourceSummary, RoleInfo, RoutineKind,
    RoutineRef, SequenceRef, ServiceKind, TableId, TableRef, TablespaceInfo, TriggerInfo,
    quote_ident,
};
use uuid::Uuid;

use super::{
    ExplorerEvent, ExplorerRow, NodeKind, ObjectExplorer, StatusTone, TableGroupKind,
    resource_action, status_level_tone,
};
use crate::connection_color;
use crate::connections::{CatalogScope, ConnectionStatus, TableKey};
use crate::env_style;
use crate::icons::{Lucide, service_brand_icon};
use crate::motion::status_dot;

/// One command a row can run against the explorer.
type RowAction = Rc<dyn Fn(&mut ObjectExplorer, &mut Window, &mut Context<ObjectExplorer>)>;

/// Fixed height shared by every explorer row so the virtualised list stays uniform.
const ROW_HEIGHT: Pixels = px(28.);

/// Side of the rounded container that centres a connection's service brand mark.
const CONNECTION_ICON_BOX: Pixels = px(22.);

/// Size of the full-colour service brand mark on a connection row.
const CONNECTION_ICON_SIZE: Pixels = px(18.);

/// Formats an estimated row count with compact K/M/B/T suffixes.
fn format_row_count(count: u64) -> String {
    if count < 1_000 {
        return count.to_string();
    }
    const UNITS: [&str; 4] = ["K", "M", "B", "T"];
    let mut value = count as f64 / 1_000.0;
    let mut unit_index = 0usize;
    while value >= 1_000.0 && unit_index + 1 < UNITS.len() {
        value /= 1_000.0;
        unit_index += 1;
    }
    loop {
        let decimals = if value < 10.0 { 1 } else { 0 };
        let rounded = if decimals == 1 {
            (value * 10.0).round() / 10.0
        } else {
            value.round()
        };
        if rounded >= 1_000.0 && unit_index + 1 < UNITS.len() {
            unit_index += 1;
            value /= 1_000.0;
            continue;
        }
        let unit = UNITS[unit_index];
        if decimals == 0 {
            return format!("{rounded:.0}{unit}");
        }
        let formatted = format!("{rounded:.1}");
        let trimmed = formatted.strip_suffix(".0").unwrap_or(&formatted);
        return format!("{trimmed}{unit}");
    }
}

/// Formats an integer with comma thousands separators for tooltips.
fn format_row_count_commas(count: u64) -> String {
    let digits = count.to_string();
    let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(character);
    }
    formatted
}

/// Tooltip of a table/collection count pill, using `documents` for document databases.
fn row_estimate_tooltip_for(count: u64, document: bool) -> String {
    let unit = if document { "documents" } else { "rows" };
    format!("≈ {} {unit} (estimate)", format_row_count_commas(count))
}

fn routine_arguments(routine: &RoutineRef) -> Option<String> {
    routine
        .arguments
        .as_deref()
        .filter(|arguments| !arguments.is_empty())
        .map(|arguments| format!("({arguments})"))
}

fn sequence_tooltip(sequence: &SequenceRef) -> String {
    let mut parts = Vec::new();
    if !sequence.data_type.is_empty() {
        parts.push(sequence.data_type.clone());
    }
    if let Some(start) = sequence
        .start_value
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        parts.push(format!("start {start}"));
    }
    if let Some(increment) = sequence
        .increment
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        parts.push(format!("increment {increment}"));
    }
    if let Some(current) = sequence
        .current_value
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        parts.push(format!("current {current}"));
    }
    parts.join(" · ")
}

fn index_columns_label(index: &ObjectIndex) -> String {
    format!("({})", index.columns.join(", "))
}

fn foreign_key_target(foreign_key: &ForeignKey) -> String {
    let reference = if foreign_key.ref_schema.is_empty() {
        format!(
            "{}({})",
            foreign_key.ref_table,
            foreign_key.ref_columns.join(", ")
        )
    } else {
        format!(
            "{}.{}({})",
            foreign_key.ref_schema,
            foreign_key.ref_table,
            foreign_key.ref_columns.join(", ")
        )
    };
    format!("{} → {reference}", foreign_key.columns.join(", "))
}

fn trigger_timing(trigger: &TriggerInfo) -> String {
    if trigger.events.is_empty() {
        trigger.timing.clone()
    } else {
        format!("{} {}", trigger.timing, trigger.events.join(", "))
    }
}

fn table_group_icon(group: TableGroupKind) -> Lucide {
    match group {
        TableGroupKind::Indexes => Lucide::Layers,
        TableGroupKind::ForeignKeys => Lucide::Link,
        TableGroupKind::Triggers => Lucide::Zap,
    }
}

fn compact_tag(label: impl Into<SharedString>, mono: bool, theme: &Theme) -> Div {
    let mut tag = div()
        .flex_shrink_0()
        .h(px(16.))
        .px(px(4.))
        .rounded(px(4.))
        .flex()
        .items_center()
        .bg(theme.secondary)
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(label.into());
    if mono {
        tag = tag.font_family(theme.mono_font_family.clone());
    }
    tag
}

fn trailing_text(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .flex_shrink_0()
        .max_w(px(190.))
        .truncate()
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(text.into())
}

fn mono_trailing_text(text: impl Into<SharedString>, theme: &Theme) -> Div {
    trailing_text(text, theme).font_family(theme.mono_font_family.clone())
}

/// Icon of one administration object folder.
fn admin_folder_icon(kind: AdminObjectKind) -> Lucide {
    match kind {
        AdminObjectKind::Roles
        | AdminObjectKind::ServerPrincipals
        | AdminObjectKind::DatabasePrincipals => Lucide::Users,
        AdminObjectKind::Tablespaces => Lucide::HardDrive,
        AdminObjectKind::LinkedServers => Lucide::Link,
    }
}

/// Joins non-empty parts with the explorer's secondary-text separator.
fn join_parts<'a>(parts: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let parts: Vec<&str> = parts
        .into_iter()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Up to two inline badge tags, with the full details exposed as a tooltip.
fn badge_strip(
    selector: String,
    tags: &[&str],
    tooltip: Option<String>,
    theme: &Theme,
) -> Option<AnyElement> {
    if tags.is_empty() {
        return None;
    }
    let mut strip = div().flex().items_center().gap(px(3.)).flex_shrink_0();
    for tag in tags.iter().take(2) {
        strip = strip.child(compact_tag(*tag, false, theme));
    }
    if let Some(tooltip) = tooltip {
        Some(
            strip
                .id(selector)
                .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                .into_any_element(),
        )
    } else {
        Some(strip.into_any_element())
    }
}

fn role_tags(role: &RoleInfo) -> Vec<&'static str> {
    let mut tags = Vec::new();
    if role.attributes.superuser {
        tags.push("super");
    }
    if !role.attributes.can_login {
        tags.push("nologin");
    }
    if role.is_system {
        tags.push("built-in");
    }
    tags
}

fn role_badge_tooltip(role: &RoleInfo) -> Option<String> {
    let mut parts = Vec::new();
    if role.attributes.superuser {
        parts.push("superuser".to_string());
    }
    if !role.attributes.can_login {
        parts.push("nologin".to_string());
    }
    if role.is_system {
        parts.push("built-in system role".to_string());
    }
    if let Some(comment) = role
        .comment
        .as_deref()
        .map(str::trim)
        .filter(|comment| !comment.is_empty())
    {
        parts.push(comment.to_string());
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn tablespace_tooltip(tablespace: &TablespaceInfo) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(location) = tablespace
        .location
        .as_deref()
        .map(str::trim)
        .filter(|location| !location.is_empty())
    {
        parts.push(format!("location: {location}"));
    }
    if let Some(comment) = tablespace
        .comment
        .as_deref()
        .map(str::trim)
        .filter(|comment| !comment.is_empty())
    {
        parts.push(comment.to_string());
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn principal_tags(principal: &PrincipalInfo) -> Vec<&'static str> {
    let mut tags = Vec::new();
    if principal.is_disabled {
        tags.push("disabled");
    }
    if principal.is_role {
        tags.push("role");
    }
    if principal.is_fixed {
        tags.push("fixed");
    }
    tags
}

fn principal_badge_tooltip(principal: &PrincipalInfo) -> Option<String> {
    let mut parts = Vec::new();
    if principal.is_disabled {
        parts.push("disabled".to_string());
    }
    if principal.is_role {
        parts.push("role".to_string());
    }
    if principal.is_fixed {
        parts.push("fixed role".to_string());
    }
    if !principal.type_desc.is_empty() {
        parts.push(principal.type_desc.clone());
    }
    if let Some(default_database) = principal.default_database.as_deref() {
        parts.push(format!("default db: {default_database}"));
    }
    if let Some(default_schema) = principal.default_schema.as_deref() {
        parts.push(format!("default schema: {default_schema}"));
    }
    if let Some(login) = principal.login_name.as_deref() {
        parts.push(format!("login: {login}"));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn linked_server_secondary(server: &LinkedServerInfo) -> Option<String> {
    join_parts([
        server.provider.as_deref().unwrap_or(""),
        server.data_source.as_deref().unwrap_or(""),
    ])
}

fn linked_server_tooltip(server: &LinkedServerInfo) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(product) = server.product.as_deref() {
        parts.push(format!("Product: {product}"));
    }
    if let Some(catalog) = server.catalog.as_deref() {
        parts.push(format!("Catalog: {catalog}"));
    }
    if let Some(provider) = server.provider.as_deref() {
        parts.push(format!("Provider: {provider}"));
    }
    if let Some(data_source) = server.data_source.as_deref() {
        parts.push(format!("Data source: {data_source}"));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Renders one visible row.
pub(super) fn explorer_row(
    row: &ExplorerRow,
    selected: bool,
    focused: bool,
    entity: &WeakEntity<ObjectExplorer>,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let prod = matches!(
        &row.kind,
        NodeKind::Connection { profile, .. } if profile.environment == Environment::Prod
    );
    let environment_badge = if row.show_environment {
        match &row.kind {
            NodeKind::Connection { profile, .. } => {
                Some(env_style::accent_color(profile.environment, cx))
            }
            _ => None,
        }
    } else {
        None
    };
    let group = SharedString::from(format!("explorer-row-{}", row.id.0));
    let read_only = row.kind.connection_id().is_some_and(|connection_id| {
        entity
            .read_with(&*cx, |explorer, cx| {
                explorer
                    .profiles
                    .read(cx)
                    .profile(connection_id)
                    .is_some_and(|profile| profile.read_only)
            })
            .unwrap_or(false)
    });
    let disclosure = disclosure(row, entity, cx);
    let label = row
        .label()
        .map(str::to_string)
        .unwrap_or_else(|| match &row.kind {
            NodeKind::InlineLoading { label } => label.clone(),
            NodeKind::InlineError { message, .. } => format!("Error: {message}"),
            _ => String::new(),
        });

    let is_connection_row = matches!(row.kind, NodeKind::Connection { .. });
    let mut element = h_flex()
        .id(row.id.0.clone())
        .debug_selector({
            let selector = group.to_string();
            move || selector.clone()
        })
        .role(Role::TreeItem)
        .aria_label(label)
        .aria_level(row.depth + 1)
        .aria_selected(selected)
        .when(row.expandable, |this| this.aria_expanded(row.expanded))
        .group(group.clone())
        .relative()
        .w_full()
        .h(ROW_HEIGHT)
        .pl(px(6. + 12. * row.depth as f32))
        .pr(px(4.))
        .gap_1p5()
        .items_center()
        .text_sm()
        .cursor_pointer()
        .when(selected, |this| this.bg(theme.list_active))
        .when(!selected, |this| {
            let this = if let Some(color) = row.color {
                this.bg(connection_color::tint(color, theme.is_dark()))
            } else {
                this
            };
            this.hover(|this| this.bg(theme.list_hover))
        });

    if selected && (focused || is_connection_row) {
        let accent = match &row.kind {
            NodeKind::Connection { profile, .. } => profile
                .color
                .map(|color| connection_color::accent(color, theme.is_dark()))
                .unwrap_or(theme.primary),
            _ => theme.primary,
        };
        let thickness = if is_connection_row { px(2.5) } else { px(2.) };
        element = element.child(
            div()
                .absolute()
                .left_0()
                .top(px(3.))
                .bottom(px(3.))
                .w(thickness)
                .rounded(px(1.25))
                .bg(accent),
        );
    }
    if prod && !(selected && is_connection_row) {
        element = element.child(
            div()
                .absolute()
                .left_0()
                .top(px(3.))
                .bottom(px(3.))
                .w(px(2.))
                .bg(theme.danger),
        );
    }

    match &row.kind {
        NodeKind::EnvGroup { environment, count } => {
            element = element
                .child(disclosure)
                .child(
                    div()
                        .size(px(6.))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(env_style::accent_color(*environment, cx)),
                )
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.muted_foreground)
                        .child(env_style::tag_label(*environment).to_string()),
                )
                .child(Tag::secondary().small().child(count.to_string()));
        }
        NodeKind::KindGroup { kind, count, .. } => {
            element = element
                .child(disclosure)
                .child(service_brand_icon(*kind, px(15.)))
                .child(label_text(row, LabelStyle::Normal, &theme))
                .child(Tag::secondary().small().child(count.to_string()));
        }
        NodeKind::Connection {
            profile, status, ..
        } => {
            let status_color = match status {
                ConnectionStatus::Ready => None,
                ConnectionStatus::Connecting => Some(theme.warning),
                ConnectionStatus::Failed(_) => Some(theme.danger),
                ConnectionStatus::Idle => None,
            };
            element = element
                .child(disclosure)
                .child(
                    div()
                        .relative()
                        .size(CONNECTION_ICON_BOX)
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .child(service_brand_icon(profile.kind, CONNECTION_ICON_SIZE))
                        .when(matches!(status, ConnectionStatus::Ready), |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .right(px(-2.))
                                    .bottom(px(-2.))
                                    .size(px(7.))
                                    .rounded_full()
                                    .bg(theme.success)
                                    .border_1()
                                    .border_color(theme.sidebar),
                            )
                        }),
                )
                .when_some(environment_badge, |this, color| {
                    this.child(div().size(px(6.)).flex_shrink_0().rounded_full().bg(color))
                })
                .when_some(profile.color, |this, color| {
                    this.child(connection_color::swatch(color, theme.is_dark()))
                })
                .child(label_text(row, LabelStyle::Medium, &theme))
                .when_some(row.badge.clone(), |this, badge| {
                    this.child(
                        div()
                            .flex_shrink_0()
                            .h(px(16.))
                            .px(px(5.))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.secondary.opacity(0.65))
                            .flex()
                            .items_center()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(10.))
                            .font_semibold()
                            .text_color(theme.muted_foreground)
                            .child(badge),
                    )
                })
                .when_some(profile.ssh.as_ref(), |this, ssh| {
                    let tooltip =
                        format!("SSH tunnel via {}@{}:{}", ssh.username, ssh.host, ssh.port);
                    this.child(
                        compact_tag("SSH", true, &theme)
                            .id(format!("explorer-ssh-badge-{}", profile.id))
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip.clone()).build(window, cx)
                            }),
                    )
                })
                .when_some(status_color, |this, color| this.child(status_dot(color)));
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::DatabasesFolder {
            connection_id,
            visible,
            total,
        } => {
            element = element
                .child(disclosure)
                .child(folder_icon(&theme))
                .child(label_text(row, LabelStyle::Normal, &theme));
            // No hover-action overlay here: it would cover the visibility pill on hover and
            // swallow its clicks. The refresh button sits inline right before the pill instead.
            let refresh = icon_action(
                format!("{}-refresh", row.id.0),
                Lucide::RefreshCw,
                "Refresh databases",
                entity,
                refresh_action((*connection_id, CatalogScope::Databases)),
            )
            .invisible()
            .group_hover(group.clone(), move |style| style.visible());
            element = element.child(refresh);
            if let Some(total) = total {
                let visible = visible.unwrap_or(*total);
                let label = if visible < *total {
                    format!("{visible} of {total}")
                } else {
                    total.to_string()
                };
                let entity = entity.clone();
                let connection_id = *connection_id;
                let selector = format!("{}-configure", row.id.0);
                let debug_selector = selector.clone();
                element = element.child(
                    div()
                        .id(selector)
                        .debug_selector(move || debug_selector.clone())
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .h(px(18.))
                        .px(px(6.))
                        .rounded(px(9.))
                        .bg(theme.secondary)
                        .cursor_pointer()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .hover(|this| this.bg(theme.list_hover))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let _ = entity.update(cx, |_, cx| {
                                cx.emit(ExplorerEvent::ConfigureDatabases(connection_id));
                            });
                        })
                        .child(label),
                );
            }
        }
        NodeKind::Database { is_default, .. } => {
            let style = if *is_default {
                LabelStyle::Strong
            } else {
                LabelStyle::Normal
            };
            element = element
                .child(disclosure)
                .child(
                    Icon::from(Lucide::Database)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, style, &theme));
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::NamespacesFolder { kind, count, .. } => {
            element = element
                .child(disclosure)
                .child(
                    Icon::from(root_folder_icon(kind))
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, LabelStyle::Normal, &theme))
                .when_some(*count, |this, count| this.child(count_text(count, &theme)));
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::Namespace { is_default, .. } => {
            let style = if *is_default {
                LabelStyle::Strong
            } else {
                LabelStyle::Normal
            };
            element = element
                .child(disclosure)
                .child(
                    Icon::from(Lucide::Boxes)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, style, &theme));
        }
        NodeKind::ResourceFolder { kind, count, .. } => {
            element = element
                .child(disclosure)
                .child(
                    Icon::from(resource_icon(kind))
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, LabelStyle::Normal, &theme))
                .when_some(*count, |this, count| this.child(count_text(count, &theme)));
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::Resource { summary, .. } => {
            let tone = status_level_tone(summary.level);
            element = element
                .child(disclosure)
                .child(status_dot(status_tone_color(tone, &theme)))
                .child(
                    Icon::from(resource_icon(&summary.reference.kind))
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, LabelStyle::Normal, &theme))
                .when_some(row.secondary_text.clone(), |this, detail| {
                    this.child(
                        div()
                            .flex_shrink_0()
                            .max_w(px(190.))
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(detail),
                    )
                });
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::Schema { .. } => {
            element = element
                .child(disclosure)
                .child(folder_icon(&theme))
                .child(label_text(row, LabelStyle::Normal, &theme));
        }
        NodeKind::TablesFolder { count, .. } => {
            element = element
                .child(disclosure)
                .child(folder_icon(&theme))
                .child(label_text(row, LabelStyle::Normal, &theme))
                .child(count_text(*count, &theme));
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::ViewsFolder { count, .. } => {
            element = element
                .child(disclosure)
                .child(folder_icon(&theme))
                .child(label_text(row, LabelStyle::Normal, &theme))
                .child(count_text(*count, &theme));
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::RoutinesFolder { count, .. } => {
            element = element
                .child(disclosure)
                .child(
                    Icon::from(Lucide::SquareFunction)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, LabelStyle::Normal, &theme))
                .when_some(*count, |this, count| this.child(count_text(count, &theme)));
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::Routine { routine, .. } => {
            let is_procedure = matches!(routine.kind, RoutineKind::Procedure);
            let icon = if is_procedure {
                Lucide::SquareTerminal
            } else {
                Lucide::SquareFunction
            };
            let tag = if is_procedure { "proc" } else { "fn" };
            element = element
                .child(disclosure)
                .child(Icon::from(icon).xsmall().text_color(theme.muted_foreground))
                .child(compact_tag(tag, false, &theme))
                .child(label_text(row, LabelStyle::Normal, &theme))
                .when_some(routine_arguments(routine), |this, arguments| {
                    this.child(trailing_text(arguments, &theme))
                });
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::SequencesFolder { count, .. } => {
            element = element
                .child(disclosure)
                .child(
                    Icon::from(Lucide::ListOrdered)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, LabelStyle::Normal, &theme))
                .when_some(*count, |this, count| this.child(count_text(count, &theme)));
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::Sequence { sequence, .. } => {
            let tooltip = sequence_tooltip(sequence);
            element = element
                .child(disclosure)
                .child(
                    Icon::from(Lucide::ListOrdered)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, LabelStyle::Normal, &theme))
                .child(
                    trailing_text(sequence.data_type.clone(), &theme)
                        .id(format!("{}-sequence-info", row.id.0))
                        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx)),
                );
        }
        NodeKind::Relation { table, is_view, .. } => {
            let icon = if *is_view { Lucide::Eye } else { Lucide::Table };
            element = element
                .child(disclosure)
                .child(Icon::from(icon).xsmall().text_color(theme.muted_foreground))
                .child(label_text(row, LabelStyle::Normal, &theme));
            if !*is_view && let Some(count) = table.row_estimate {
                let tooltip = row_estimate_tooltip_for(count, row.document);
                element = element.child(
                    div()
                        .id(format!("{}-row-count", row.id.0))
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .h(px(16.))
                        .px(px(5.))
                        .rounded(px(4.))
                        .bg(theme.secondary)
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.muted_foreground)
                        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                        .child(format_row_count(count)),
                );
            }
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::TableGroup {
            group: kind, count, ..
        } => {
            element = element
                .child(disclosure)
                .child(
                    Icon::from(table_group_icon(*kind))
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, LabelStyle::Normal, &theme))
                .child(count_text(*count, &theme));
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::Index { index, .. } => {
            let icon = if index.primary {
                Lucide::KeyRound
            } else {
                Lucide::Layers
            };
            element = element
                .child(disclosure)
                .child(Icon::from(icon).xsmall().text_color(theme.muted_foreground))
                .child(label_text(row, LabelStyle::Normal, &theme));
            if index.primary {
                element = element.child(compact_tag("PK", true, &theme));
            } else if index.unique {
                element = element.child(compact_tag("UQ", true, &theme));
            }
            element = element.child(trailing_text(index_columns_label(index), &theme));
        }
        NodeKind::ForeignKey { foreign_key, .. } => {
            element = element
                .child(disclosure)
                .child(
                    Icon::from(Lucide::Link)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, LabelStyle::Normal, &theme))
                .child(trailing_text(foreign_key_target(foreign_key), &theme));
        }
        NodeKind::Trigger { trigger, .. } => {
            let style = if trigger.enabled {
                LabelStyle::Normal
            } else {
                LabelStyle::Muted
            };
            let timing = trigger_timing(trigger);
            element = element
                .child(disclosure)
                .child(
                    Icon::from(Lucide::Zap)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, style, &theme))
                .child(trailing_text(timing, &theme));
            if !trigger.enabled {
                element = element.child(compact_tag("off", false, &theme));
            }
        }
        NodeKind::ColumnsFolder { count, .. } => {
            element = element
                .child(disclosure)
                .child(
                    Icon::from(Lucide::Columns3)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, LabelStyle::Normal, &theme))
                .when_some(*count, |this, count| this.child(count_text(count, &theme)));
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::Column {
            type_name,
            is_pk,
            is_fk,
            ..
        } => {
            let marker = if *is_pk {
                div()
                    .w(px(14.))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::from(Lucide::KeyRound)
                            .xsmall()
                            .text_color(theme.primary),
                    )
            } else if *is_fk {
                div()
                    .w(px(14.))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .child(Icon::from(Lucide::Link).xsmall().text_color(theme.info))
            } else {
                div().w(px(14.)).flex_shrink_0()
            };
            element = element
                .child(disclosure)
                .child(marker)
                .child(label_text(row, LabelStyle::Normal, &theme))
                .when_some(type_name.clone(), |this, type_name| {
                    this.child(mono_trailing_text(type_name, &theme))
                });
        }
        NodeKind::ServerObjectsFolder { .. } => {
            element = element
                .child(disclosure)
                .child(
                    Icon::from(Lucide::Server)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(label_text(row, LabelStyle::Normal, &theme));
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::AdminFolder {
            kind,
            count,
            partial,
            ..
        } => {
            let icon: AnyElement = if *partial {
                div()
                    .id(format!("{}-partial", row.id.0))
                    .tooltip(|window, cx| {
                        Tooltip::new("Only principals visible to your login are listed")
                            .build(window, cx)
                    })
                    .child(
                        Icon::from(admin_folder_icon(*kind))
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    )
                    .into_any_element()
            } else {
                Icon::from(admin_folder_icon(*kind))
                    .xsmall()
                    .text_color(theme.muted_foreground)
                    .into_any_element()
            };
            element = element
                .child(disclosure)
                .child(icon)
                .child(label_text(row, LabelStyle::Normal, &theme))
                .when_some(*count, |this, count| this.child(count_text(count, &theme)));
            if let Some(actions) = hover_actions(row, &group, selected, &theme, entity, read_only) {
                element = element.child(actions);
            }
        }
        NodeKind::AdminObject { object, .. } => match object {
            AdminObject::Role(role) => {
                let icon = if role.attributes.can_login {
                    Lucide::User
                } else {
                    Lucide::Users
                };
                element = element
                    .child(disclosure)
                    .child(Icon::from(icon).xsmall().text_color(theme.muted_foreground))
                    .child(label_text(row, LabelStyle::Normal, &theme));
                let tags = role_tags(role);
                if let Some(badges) = badge_strip(
                    format!("{}-badges", row.id.0),
                    &tags,
                    role_badge_tooltip(role),
                    &theme,
                ) {
                    element = element.child(badges);
                }
            }
            AdminObject::Tablespace(tablespace) => {
                element = element
                    .child(disclosure)
                    .child(
                        Icon::from(Lucide::HardDrive)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    )
                    .child(label_text(row, LabelStyle::Normal, &theme));
                let owner = if let Some(tooltip) = tablespace_tooltip(tablespace) {
                    trailing_text(tablespace.owner.clone(), &theme)
                        .id(format!("{}-info", row.id.0))
                        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                        .into_any_element()
                } else {
                    trailing_text(tablespace.owner.clone(), &theme).into_any_element()
                };
                element = element.child(owner);
            }
            AdminObject::Principal(principal) => {
                let icon = if principal.is_role {
                    Lucide::Users
                } else {
                    Lucide::User
                };
                let style = if principal.is_disabled {
                    LabelStyle::Muted
                } else {
                    LabelStyle::Normal
                };
                element = element
                    .child(disclosure)
                    .child(Icon::from(icon).xsmall().text_color(theme.muted_foreground))
                    .child(label_text(row, style, &theme));
                let tags = principal_tags(principal);
                if let Some(badges) = badge_strip(
                    format!("{}-badges", row.id.0),
                    &tags,
                    principal_badge_tooltip(principal),
                    &theme,
                ) {
                    element = element.child(badges);
                }
            }
            AdminObject::LinkedServer(server) => {
                element = element
                    .child(disclosure)
                    .child(
                        Icon::from(Lucide::Link)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    )
                    .child(label_text(row, LabelStyle::Normal, &theme));
                if let Some(secondary) = linked_server_secondary(server) {
                    let text = if let Some(tooltip) = linked_server_tooltip(server) {
                        trailing_text(secondary, &theme)
                            .id(format!("{}-info", row.id.0))
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip.clone()).build(window, cx)
                            })
                            .into_any_element()
                    } else {
                        trailing_text(secondary, &theme).into_any_element()
                    };
                    element = element.child(text);
                }
            }
        },
        NodeKind::InlineError { message, .. } => {
            element = element
                .child(div().w(px(14.)).flex_shrink_0())
                .child(
                    Icon::from(Lucide::TriangleAlert)
                        .xsmall()
                        .text_color(theme.danger),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(message.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.danger)
                        .child("Retry"),
                );
        }
        NodeKind::InlineLoading { label } => {
            element = element
                .child(
                    div()
                        .w(px(14.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Spinner::new().xsmall()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(label.clone()),
                );
        }
        NodeKind::Generic { leaf, .. } => {
            element = element
                .child(disclosure)
                .child(label_text(row, LabelStyle::Normal, &theme))
                .when(!leaf, |this| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("…"),
                    )
                });
        }
    }

    let click_row = row.clone();
    let click_entity = entity.clone();
    element = element.on_click(move |event, window, cx| {
        let click_count = event.click_count();
        let modifiers = event.modifiers();
        let _ = click_entity.update(cx, |this, cx| {
            this.on_row_click(click_row.clone(), click_count, modifiers, window, cx);
        });
    });

    with_context_menu(element, row, entity)
}

/// The row label, with the filter match highlighted.
fn label_text(row: &ExplorerRow, style: LabelStyle, theme: &Theme) -> AnyElement {
    let Some(label) = row.label() else {
        return div().into_any_element();
    };
    let mut container = div().flex_1().min_w_0().truncate();
    match style {
        LabelStyle::Strong => container = container.font_semibold(),
        LabelStyle::Medium => container = container.font_medium(),
        LabelStyle::Normal | LabelStyle::Muted => {}
    }
    if style == LabelStyle::Muted {
        container = container.text_color(theme.muted_foreground);
    }
    let range = row.match_range.clone().filter(|range| {
        range.end <= label.len()
            && label.is_char_boundary(range.start)
            && label.is_char_boundary(range.end)
    });
    let Some(range) = range else {
        return container.child(label.to_string()).into_any_element();
    };
    container
        .child(StyledText::new(label.to_string()).with_highlights([(
            range,
            HighlightStyle {
                color: Some(theme.primary),
                font_weight: Some(FontWeight::BOLD),
                ..HighlightStyle::default()
            },
        )]))
        .into_any_element()
}

/// How a row label is emphasised.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LabelStyle {
    /// Regular sidebar foreground.
    Normal,
    /// Medium weight, used for top-level connection labels.
    Medium,
    /// Slightly heavier, used for the database the connection opens on.
    Strong,
    /// Dimmed, used for disabled triggers.
    Muted,
}

/// The chevron (or spinner) in front of a row's icon.
fn disclosure(row: &ExplorerRow, entity: &WeakEntity<ObjectExplorer>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    if row.loading {
        return div()
            .w(px(14.))
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(Spinner::new().xsmall())
            .into_any_element();
    }
    if !row.expandable {
        return div().w(px(14.)).flex_shrink_0().into_any_element();
    }

    let icon = if row.expanded {
        Lucide::ChevronDown
    } else {
        Lucide::ChevronRight
    };
    let row = row.clone();
    let entity = entity.clone();
    div()
        .id(format!("{}-disclosure", row.id.0))
        .size(px(14.))
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(3.))
        .hover(|this| this.bg(theme.list_hover))
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let row = row.clone();
            let _ = entity.update(cx, |this, cx| this.toggle_row(&row, window, cx));
        })
        .child(
            Icon::from(icon)
                .xsmall()
                .text_color(cx.theme().muted_foreground),
        )
        .into_any_element()
}

fn folder_icon(theme: &Theme) -> Icon {
    Icon::from(Lucide::Folder)
        .xsmall()
        .text_color(theme.muted_foreground)
}

/// Icon of one resource kind.
fn resource_icon(kind: &ResourceKind) -> Lucide {
    match kind {
        ResourceKind::Namespace => Lucide::Boxes,
        ResourceKind::Pod => Lucide::Box,
        ResourceKind::Deployment => Lucide::Layers,
        ResourceKind::Service => Lucide::Network,
        ResourceKind::Other(label) => match label.as_str() {
            "Database" => Lucide::Database,
            "VHost" => Lucide::Network,
            "Bucket" => Lucide::HardDrive,
            "Job" => Lucide::Bot,
            _ => Lucide::FileBox,
        },
        _ => Lucide::FileBox,
    }
}

/// Icon of the root resource folder of a connection.
fn root_folder_icon(kind: &ResourceKind) -> Lucide {
    match kind {
        ResourceKind::Namespace => Lucide::Folder,
        _ => resource_icon(kind),
    }
}

/// Theme color of one status tone.
fn status_tone_color(tone: StatusTone, theme: &Theme) -> Hsla {
    match tone {
        StatusTone::Ok => theme.success,
        StatusTone::Progressing => theme.info,
        StatusTone::Warning => theme.warning,
        StatusTone::Error => theme.danger,
        StatusTone::Unknown => theme.muted_foreground,
    }
}

fn count_text(count: usize, theme: &Theme) -> Div {
    div()
        .flex_shrink_0()
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(count.to_string())
}

/// The right-aligned actions of a row, overlaid on hover or while selected.
///
/// The strip is absolutely positioned and hidden while the row is idle: an action strip in normal
/// flex flow would reserve horizontal space (pushing the status dot and the `RO` tag toward the
/// middle of the row) and its buttons would still take clicks and show tooltips while faded out.
fn hover_actions(
    row: &ExplorerRow,
    group: &SharedString,
    selected: bool,
    theme: &Theme,
    entity: &WeakEntity<ObjectExplorer>,
    read_only: bool,
) -> Option<AnyElement> {
    let actions = row_actions(row, read_only);
    if actions.is_empty() {
        return None;
    }

    // The strip sits on top of the row content, so its background must be fully opaque to occlude
    // trailing indicators (status dots, `RO` tags, folder counts) without double-blending the
    // semi-transparent `list_active` / `list_hover` tints or the per-connection row tint.
    let sidebar_bg = theme.tokens.sidebar.color;
    let is_dark = theme.is_dark();
    let fill = |hovered: bool| {
        let overlay = if selected {
            theme.list_active
        } else if hovered {
            theme.list_hover
        } else {
            row.color
                .map(|color| connection_color::tint(color, is_dark))
                .unwrap_or_else(Hsla::transparent_black)
        };
        sidebar_bg.blend(overlay)
    };
    let resting_background = fill(false);
    let hover_background = fill(true);

    let mut strip = h_flex()
        .absolute()
        // The strip covers the row's right edge (including its right padding) so the status dot
        // of a connection row can never peek out beside the action icons on hover.
        .right_0()
        .top_0()
        .bottom_0()
        .items_center()
        .pl_2()
        .pr_1()
        .gap(px(1.))
        .flex_shrink_0()
        .bg(resting_background)
        .debug_selector({
            let selector = format!("{group}-actions");
            move || selector.clone()
        })
        .group_hover(group.clone(), move |style| {
            style.visible().bg(hover_background)
        });
    if selected {
        strip = strip.visible();
    } else {
        // A hidden element keeps its laid-out box (it is absolutely positioned, so it costs no
        // row space) but is not painted and inserts no hitboxes, so an idle row neither routes a
        // click to an invisible button nor shows its tooltip.
        strip = strip.invisible();
    }
    for action in actions {
        strip = strip.child(icon_action(
            format!("{}-{}", row.id.0, action.key),
            action.icon,
            action.tooltip,
            entity,
            action.run,
        ));
    }
    Some(strip.into_any_element())
}

/// One command in a row's action strip or context menu.
struct RowCommand {
    key: &'static str,
    icon: Lucide,
    tooltip: &'static str,
    run: RowAction,
}

fn row_actions(row: &ExplorerRow, read_only: bool) -> Vec<RowCommand> {
    let mut actions = Vec::new();
    match &row.kind {
        NodeKind::Connection {
            profile,
            has_live_session,
            ..
        } => {
            let id = profile.id;
            actions.push(RowCommand {
                key: "refresh",
                icon: Lucide::RefreshCw,
                tooltip: "Refresh catalog",
                run: refresh_action((id, CatalogScope::All)),
            });
            if !row.document {
                actions.push(RowCommand {
                    key: "console",
                    icon: Lucide::FileCode,
                    tooltip: "Open console",
                    run: open_console_action(id, None),
                });
            }
            if *has_live_session {
                actions.push(RowCommand {
                    key: "disconnect",
                    icon: Lucide::Unplug,
                    tooltip: "Disconnect",
                    run: Rc::new(move |this, _, cx| {
                        this.connections
                            .update(cx, |manager, cx| manager.disconnect(id, cx));
                    }),
                });
            }
            actions.push(RowCommand {
                key: "edit",
                icon: Lucide::SquarePen,
                tooltip: "Edit connection",
                run: Rc::new(move |_, _, cx| cx.emit(ExplorerEvent::Edit(id))),
            });
            actions.push(RowCommand {
                key: "delete",
                icon: Lucide::Trash,
                tooltip: "Delete connection",
                run: Rc::new(move |_, _, cx| cx.emit(ExplorerEvent::Delete(id))),
            });
        }
        NodeKind::Database {
            connection_id,
            name,
            ..
        } => {
            if !row.document {
                actions.push(RowCommand {
                    key: "console",
                    icon: Lucide::FileCode,
                    tooltip: "New console on this database",
                    run: new_console_action(*connection_id, Some(name.clone())),
                });
            }
        }
        NodeKind::Relation {
            connection_id,
            database,
            table,
            ..
        } => {
            if row.document {
                actions.push(RowCommand {
                    key: "open",
                    icon: Lucide::Play,
                    tooltip: "Open",
                    run: select_table_action(*connection_id, Some(database.clone()), table.clone()),
                });
                actions.push(RowCommand {
                    key: "copy",
                    icon: Lucide::Copy,
                    tooltip: "Copy name",
                    run: copy_name_action(table.name.clone()),
                });
                actions.push(RowCommand {
                    key: "refresh",
                    icon: Lucide::RefreshCw,
                    tooltip: "Refresh",
                    run: refresh_action((
                        *connection_id,
                        CatalogScope::Details(TableKey::from_ref(Some(database.clone()), table)),
                    )),
                });
            } else {
                actions.push(RowCommand {
                    key: "select",
                    icon: Lucide::Play,
                    tooltip: "Select first 100 rows",
                    run: select_table_action(*connection_id, Some(database.clone()), table.clone()),
                });
            }
        }
        NodeKind::Column {
            connection_id,
            name,
            ..
        } => {
            if !row.document {
                actions.push(RowCommand {
                    key: "insert",
                    icon: Lucide::Plus,
                    tooltip: "Insert name",
                    run: insert_column_action(*connection_id, name.clone()),
                });
            }
        }
        NodeKind::Resource {
            connection_id,
            summary,
        } => {
            if matches!(
                summary.reference.kind,
                ResourceKind::Pod | ResourceKind::Deployment
            ) {
                let icon = if summary.reference.kind == ResourceKind::Pod {
                    Lucide::FileCode
                } else {
                    Lucide::Terminal
                };
                actions.push(RowCommand {
                    key: "logs",
                    icon,
                    tooltip: "View logs",
                    run: resource_logs_action(*connection_id, summary.clone()),
                });
            }
        }
        NodeKind::ServerObjectsFolder { connection_id } => {
            actions.push(RowCommand {
                key: "refresh",
                icon: Lucide::RefreshCw,
                tooltip: "Refresh",
                run: refresh_server_objects_action(*connection_id),
            });
        }
        NodeKind::AdminFolder {
            connection_id,
            kind,
            ..
        } => {
            if *kind == AdminObjectKind::Roles && !read_only && !row.document {
                actions.push(RowCommand {
                    key: "new-role",
                    icon: Lucide::Plus,
                    tooltip: "New role",
                    run: open_role_action(*connection_id, None),
                });
            }
            if let Some(scope) = refresh_scope(row) {
                actions.push(RowCommand {
                    key: "refresh",
                    icon: Lucide::RefreshCw,
                    tooltip: "Refresh",
                    run: refresh_action(scope),
                });
            }
        }
        NodeKind::AdminObject {
            connection_id,
            database,
            kind,
            object,
        } => {
            match object {
                AdminObject::Role(role) => {
                    if !row.document {
                        if read_only || role.is_system {
                            actions.push(RowCommand {
                                key: "inspect",
                                icon: Lucide::Eye,
                                tooltip: "Inspect role",
                                run: open_role_action(*connection_id, Some(role.name.clone())),
                            });
                        } else {
                            actions.push(RowCommand {
                                key: "modify",
                                icon: Lucide::SquarePen,
                                tooltip: "Modify role",
                                run: open_role_action(*connection_id, Some(role.name.clone())),
                            });
                        }
                    }
                    actions.push(RowCommand {
                        key: "copy",
                        icon: Lucide::Copy,
                        tooltip: "Copy name",
                        run: copy_name_action(role.name.clone()),
                    });
                }
                AdminObject::Principal(principal) => {
                    actions.push(RowCommand {
                        key: "inspect",
                        icon: Lucide::FileSearch,
                        tooltip: "Inspect principal",
                        run: inspect_principal_action(
                            *connection_id,
                            database.clone(),
                            *kind,
                            principal.clone(),
                        ),
                    });
                    actions.push(RowCommand {
                        key: "copy",
                        icon: Lucide::Copy,
                        tooltip: "Copy name",
                        run: copy_name_action(principal.name.clone()),
                    });
                }
                AdminObject::Tablespace(tablespace) => {
                    actions.push(RowCommand {
                        key: "copy",
                        icon: Lucide::Copy,
                        tooltip: "Copy name",
                        run: copy_name_action(tablespace.name.clone()),
                    });
                }
                AdminObject::LinkedServer(server) => {
                    actions.push(RowCommand {
                        key: "copy",
                        icon: Lucide::Copy,
                        tooltip: "Copy name",
                        run: copy_name_action(server.name.clone()),
                    });
                }
            }
            if let Some(scope) = refresh_scope(row) {
                actions.push(RowCommand {
                    key: "refresh",
                    icon: Lucide::RefreshCw,
                    tooltip: "Refresh",
                    run: refresh_action(scope),
                });
            }
        }
        _ => {
            if let Some(scope) = refresh_scope(row) {
                actions.push(RowCommand {
                    key: "refresh",
                    icon: Lucide::RefreshCw,
                    tooltip: "Refresh",
                    run: refresh_action(scope),
                });
            }
        }
    }
    actions
}

fn icon_action(
    id: String,
    icon: Lucide,
    tooltip: &'static str,
    entity: &WeakEntity<ObjectExplorer>,
    action: RowAction,
) -> Button {
    let entity = entity.clone();
    let selector = id.clone();
    Button::new(id)
        .ghost()
        .xsmall()
        .icon(icon)
        .tooltip(tooltip)
        .accessibility_label(tooltip)
        .debug_selector(move || selector.clone())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let action = action.clone();
            let _ = entity.update(cx, |this, cx| action(this, window, cx));
        })
}

fn refresh_scope(row: &ExplorerRow) -> Option<(Uuid, CatalogScope)> {
    match &row.kind {
        NodeKind::Connection { profile, .. } => Some((profile.id, CatalogScope::All)),
        NodeKind::DatabasesFolder { connection_id, .. } => {
            Some((*connection_id, CatalogScope::Databases))
        }
        NodeKind::Database {
            connection_id,
            name,
            ..
        }
        | NodeKind::Schema {
            connection_id,
            database: name,
            ..
        }
        | NodeKind::TablesFolder {
            connection_id,
            database: name,
            ..
        }
        | NodeKind::ViewsFolder {
            connection_id,
            database: name,
            ..
        } => Some((
            *connection_id,
            CatalogScope::Tables {
                database: Some(name.clone()),
                schema: None,
            },
        )),
        NodeKind::ColumnsFolder {
            connection_id,
            database,
            table,
            ..
        }
        | NodeKind::TableGroup {
            connection_id,
            database,
            table,
            ..
        } => Some((
            *connection_id,
            CatalogScope::Details(TableKey::from_ref(Some(database.clone()), table)),
        )),
        NodeKind::RoutinesFolder {
            connection_id,
            database,
            ..
        }
        | NodeKind::Routine {
            connection_id,
            database,
            ..
        } => Some((
            *connection_id,
            CatalogScope::Routines {
                database: Some(database.clone()),
            },
        )),
        NodeKind::SequencesFolder {
            connection_id,
            database,
            ..
        } => Some((
            *connection_id,
            CatalogScope::Sequences {
                database: Some(database.clone()),
            },
        )),
        NodeKind::AdminFolder {
            connection_id,
            database,
            kind,
            ..
        }
        | NodeKind::AdminObject {
            connection_id,
            database,
            kind,
            ..
        } => Some((
            *connection_id,
            CatalogScope::AdminObjects {
                database: database.clone(),
                kind: *kind,
            },
        )),
        NodeKind::NamespacesFolder { connection_id, .. } => {
            Some((*connection_id, CatalogScope::ResourceRoots))
        }
        NodeKind::ResourceFolder {
            connection_id,
            namespace,
            kind,
            ..
        } => Some((
            *connection_id,
            CatalogScope::ResourceKind {
                namespace: namespace.clone(),
                kind: kind.clone(),
            },
        )),
        NodeKind::Resource {
            connection_id,
            summary,
        } => Some((
            *connection_id,
            match &summary.reference.namespace {
                Some(namespace) => CatalogScope::ResourceKind {
                    namespace: namespace.clone(),
                    kind: summary.reference.kind.clone(),
                },
                None => CatalogScope::ResourceRoots,
            },
        )),
        _ => None,
    }
}

fn refresh_action(scope: (Uuid, CatalogScope)) -> RowAction {
    Rc::new(move |this, _, cx| {
        let (connection_id, scope) = scope.clone();
        this.connections.update(cx, |manager, cx| {
            manager.refresh(connection_id, scope, cx);
        });
    })
}

fn open_terminal_action(
    connection_id: Uuid,
    namespace: Option<String>,
    external: bool,
) -> RowAction {
    Rc::new(move |_, _, cx| {
        cx.emit(ExplorerEvent::OpenTerminal {
            connection_id,
            namespace: namespace.clone(),
            external,
        });
    })
}

fn open_console_action(connection_id: Uuid, database: Option<String>) -> RowAction {
    Rc::new(move |_, _, cx| {
        cx.emit(ExplorerEvent::OpenConsole {
            connection_id,
            database: database.clone(),
        });
    })
}

fn new_console_action(connection_id: Uuid, database: Option<String>) -> RowAction {
    Rc::new(move |_, _, cx| {
        cx.emit(ExplorerEvent::NewConsole {
            connection_id,
            database: database.clone(),
        });
    })
}

fn select_table_action(
    connection_id: Uuid,
    database: Option<String>,
    table: TableRef,
) -> RowAction {
    Rc::new(move |_, _, cx| {
        cx.emit(ExplorerEvent::OpenTable {
            connection_id,
            database: database.clone(),
            table: table.clone(),
        });
    })
}

fn show_routine_definition_action(
    connection_id: Uuid,
    database: Option<String>,
    routine: RoutineRef,
) -> RowAction {
    Rc::new(move |_, _, cx| {
        cx.emit(ExplorerEvent::ShowRoutineDefinition {
            connection_id,
            database: database.clone(),
            routine: routine.clone(),
        });
    })
}

fn insert_column_action(connection_id: Uuid, name: String) -> RowAction {
    Rc::new(move |_, _, cx| {
        cx.emit(ExplorerEvent::InsertText {
            connection_id,
            text: quote_ident(&name),
        });
    })
}

/// Opens (or focuses) the log panel of a pod or deployment.
fn resource_logs_action(connection_id: Uuid, summary: ResourceSummary) -> RowAction {
    Rc::new(move |_, _, cx| {
        cx.emit(resource_action(connection_id, &summary));
    })
}

/// Opens (or focuses) the YAML / Describe viewer of a resource.
fn inspect_resource_action(connection_id: Uuid, reference: ResourceRef) -> RowAction {
    Rc::new(move |_, _, cx| {
        cx.emit(ExplorerEvent::InspectResource {
            connection_id,
            reference: reference.clone(),
        });
    })
}

/// Copies a resource name to the clipboard.
fn copy_name_action(name: String) -> RowAction {
    Rc::new(move |_, _, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(name.clone()));
    })
}

/// Opens the role editor or, with `None`, the New Role dialog.
fn open_role_action(connection_id: Uuid, role: Option<String>) -> RowAction {
    Rc::new(move |_, _, cx| {
        cx.emit(ExplorerEvent::OpenRole {
            connection_id,
            role: role.clone(),
        });
    })
}

/// Opens the principal inspector.
fn inspect_principal_action(
    connection_id: Uuid,
    database: Option<String>,
    kind: AdminObjectKind,
    principal: PrincipalInfo,
) -> RowAction {
    Rc::new(move |_, _, cx| {
        cx.emit(ExplorerEvent::InspectPrincipal {
            connection_id,
            database: database.clone(),
            kind,
            principal: principal.clone(),
        });
    })
}

/// Refreshes every server-level administration object kind of a connection.
fn refresh_server_objects_action(connection_id: Uuid) -> RowAction {
    Rc::new(move |this, _, cx| {
        let kinds: Vec<AdminObjectKind> = this
            .connections
            .read(cx)
            .catalog(connection_id)
            .map(|catalog| {
                catalog
                    .admin_kinds
                    .iter()
                    .copied()
                    .filter(|kind| !kind.is_database_scoped())
                    .collect()
            })
            .unwrap_or_default();
        this.connections.update(cx, move |manager, cx| {
            for kind in kinds {
                manager.refresh(
                    connection_id,
                    CatalogScope::AdminObjects {
                        database: None,
                        kind,
                    },
                    cx,
                );
            }
        });
    })
}

/// Opens or focuses the ER diagram that `row` can diagram, when the row is a SQL database,
/// schema, tables folder or plain table.
fn show_diagram_target(row: &ExplorerRow) -> Option<(Uuid, Option<String>, DiagramScope)> {
    if row.document {
        return None;
    }
    show_diagram_target_kind(&row.kind)
}

fn show_diagram_target_kind(kind: &NodeKind) -> Option<(Uuid, Option<String>, DiagramScope)> {
    match kind {
        NodeKind::Database {
            connection_id,
            name,
            ..
        } => Some((*connection_id, Some(name.clone()), DiagramScope::Database)),
        NodeKind::Schema {
            connection_id,
            database,
            name,
        } => {
            let scope = if name.trim().is_empty() {
                DiagramScope::Database
            } else {
                DiagramScope::Schema(name.clone())
            };
            Some((*connection_id, Some(database.clone()), scope))
        }
        NodeKind::TablesFolder {
            connection_id,
            database,
            schema,
            ..
        } => {
            let scope = if schema.trim().is_empty() {
                DiagramScope::Database
            } else {
                DiagramScope::Schema(schema.clone())
            };
            Some((*connection_id, Some(database.clone()), scope))
        }
        NodeKind::Relation {
            connection_id,
            database,
            table,
            is_view,
        } if !*is_view => Some((
            *connection_id,
            Some(database.clone()),
            DiagramScope::Table(TableId {
                schema: table.schema.clone().unwrap_or_default(),
                name: table.name.clone(),
            }),
        )),
        _ => None,
    }
}

fn show_diagram_action(
    connection_id: Uuid,
    database: Option<String>,
    scope: DiagramScope,
) -> RowAction {
    Rc::new(move |_, _, cx| {
        cx.emit(ExplorerEvent::ShowDiagram {
            connection_id,
            database: database.clone(),
            scope: scope.clone(),
        });
    })
}

fn has_context_menu(row: &ExplorerRow) -> bool {
    matches!(
        &row.kind,
        NodeKind::Connection { .. }
            | NodeKind::Database { .. }
            | NodeKind::Relation { .. }
            | NodeKind::Routine { .. }
            | NodeKind::Sequence { .. }
            | NodeKind::Index { .. }
            | NodeKind::ForeignKey { .. }
            | NodeKind::Trigger { .. }
            | NodeKind::Column { .. }
            | NodeKind::InlineError { .. }
            | NodeKind::DatabasesFolder { .. }
            | NodeKind::Schema { .. }
            | NodeKind::TablesFolder { .. }
            | NodeKind::ViewsFolder { .. }
            | NodeKind::RoutinesFolder { .. }
            | NodeKind::SequencesFolder { .. }
            | NodeKind::ColumnsFolder { .. }
            | NodeKind::TableGroup { .. }
            | NodeKind::NamespacesFolder { .. }
            | NodeKind::Namespace { .. }
            | NodeKind::ResourceFolder { .. }
            | NodeKind::Resource { .. }
            | NodeKind::ServerObjectsFolder { .. }
            | NodeKind::AdminFolder { .. }
            | NodeKind::AdminObject { .. }
    )
}

fn with_context_menu(
    element: Stateful<Div>,
    row: &ExplorerRow,
    entity: &WeakEntity<ObjectExplorer>,
) -> AnyElement {
    if !has_context_menu(row) {
        return element.into_any_element();
    }

    let row = row.clone();
    let entity = entity.clone();
    element
        .context_menu(move |mut menu, window, cx| {
            let new_console_target = match &row.kind {
                NodeKind::Connection { profile, .. }
                    if !row.document && crate::workspace_view::is_sql_kind(profile.kind) =>
                {
                    Some((profile.id, None))
                }
                NodeKind::Database {
                    connection_id,
                    name,
                    ..
                } if !row.document => Some((*connection_id, Some(name.clone()))),
                _ => None,
            };
            if let Some((connection_id, database)) = new_console_target {
                let entity = entity.clone();
                menu = menu.submenu_with_icon(
                    Some(Lucide::Plus.into()),
                    "New",
                    window,
                    cx,
                    move |sub, _, _| {
                        let entity = entity.clone();
                        let database = database.clone();
                        sub.item(
                            PopupMenuItem::new("Query Console")
                                .icon(Lucide::SquareTerminal)
                                .on_click(move |_, _, cx| {
                                    let database = database.clone();
                                    let _ = entity.update(cx, |_, cx| {
                                        cx.emit(ExplorerEvent::NewConsole {
                                            connection_id,
                                            database,
                                        });
                                    });
                                }),
                        )
                    },
                );
            }
            let selected_tables = entity
                .update(cx, |explorer, cx| {
                    if row.document {
                        return None;
                    }
                    let multi = explorer.multi.as_ref()?;
                    if !multi.tables.contains_key(&row.id) {
                        explorer.multi = None;
                        cx.notify();
                        return None;
                    }
                    if multi.tables.len() >= 2 && matches!(row.kind, NodeKind::Relation { .. }) {
                        let mut ids: Vec<TableId> = multi.tables.values().cloned().collect();
                        ids.sort();
                        ids.dedup();
                        Some(ids)
                    } else {
                        None
                    }
                })
                .ok()
                .flatten();
            let read_only = entity
                .read_with(cx, |explorer, cx| {
                    row.kind.connection_id().is_some_and(|connection_id| {
                        explorer
                            .profiles
                            .read(cx)
                            .profile(connection_id)
                            .is_some_and(|profile| profile.read_only)
                    })
                })
                .unwrap_or(false);
            for item in context_items(&row, &entity, selected_tables, read_only) {
                menu = menu.item(item);
            }
            menu
        })
        .into_any_element()
}

fn context_items(
    row: &ExplorerRow,
    entity: &WeakEntity<ObjectExplorer>,
    selected_tables: Option<Vec<TableId>>,
    read_only: bool,
) -> Vec<PopupMenuItem> {
    let mut items = Vec::new();
    match &row.kind {
        NodeKind::Connection {
            profile,
            status,
            has_live_session,
        } => {
            let id = profile.id;
            items.push(menu_item(
                "Refresh catalog",
                Lucide::RefreshCw,
                entity,
                refresh_action((id, CatalogScope::All)),
            ));
            if !row.document {
                items.push(menu_item(
                    "Open console",
                    Lucide::FileCode,
                    entity,
                    open_console_action(id, None),
                ));
            }
            if matches!(status, ConnectionStatus::Ready)
                && matches!(
                    profile.kind,
                    ServiceKind::Postgres
                        | ServiceKind::Mssql
                        | ServiceKind::MySql
                        | ServiceKind::ClickHouse
                        | ServiceKind::MongoDb
                )
            {
                items.push(menu_item(
                    "Choose visible databases…",
                    Lucide::Eye,
                    entity,
                    Rc::new(move |_, _, cx| cx.emit(ExplorerEvent::ConfigureDatabases(id))),
                ));
            }
            if *has_live_session {
                items.push(menu_item(
                    "Disconnect",
                    Lucide::Unplug,
                    entity,
                    Rc::new(move |this, _, cx| {
                        this.connections
                            .update(cx, |manager, cx| manager.disconnect(id, cx));
                    }),
                ));
            }
            if profile.kind == ServiceKind::Kubernetes {
                items.push(menu_item(
                    "Open Terminal",
                    Lucide::SquareTerminal,
                    entity,
                    open_terminal_action(id, None, false),
                ));
                items.push(menu_item(
                    "Open in External Terminal",
                    Lucide::Terminal,
                    entity,
                    open_terminal_action(id, None, true),
                ));
            }
            items.push(PopupMenuItem::separator());
            items.push(menu_item(
                "Edit connection",
                Lucide::SquarePen,
                entity,
                Rc::new(move |_, _, cx| cx.emit(ExplorerEvent::Edit(id))),
            ));
            items.push(
                menu_item(
                    "Delete connection",
                    Lucide::Trash,
                    entity,
                    Rc::new(move |_, _, cx| cx.emit(ExplorerEvent::Delete(id))),
                )
                .danger(),
            );
        }
        NodeKind::Database {
            connection_id,
            name,
            ..
        } => {
            items.push(menu_item(
                "Refresh",
                Lucide::RefreshCw,
                entity,
                refresh_action((
                    *connection_id,
                    CatalogScope::Tables {
                        database: Some(name.clone()),
                        schema: None,
                    },
                )),
            ));
            if row.document {
                items.push(menu_item(
                    "Copy Name",
                    Lucide::Copy,
                    entity,
                    copy_name_action(name.clone()),
                ));
            }
        }
        NodeKind::DatabasesFolder { connection_id, .. } => {
            let connection_id = *connection_id;
            items.push(menu_item(
                "Refresh",
                Lucide::RefreshCw,
                entity,
                refresh_action((connection_id, CatalogScope::Databases)),
            ));
            items.push(menu_item(
                "Choose visible databases…",
                Lucide::Eye,
                entity,
                Rc::new(move |_, _, cx| cx.emit(ExplorerEvent::ConfigureDatabases(connection_id))),
            ));
        }
        NodeKind::Relation {
            connection_id,
            database,
            table,
            ..
        } => {
            if row.document {
                items.push(menu_item(
                    "Open",
                    Lucide::Play,
                    entity,
                    select_table_action(*connection_id, Some(database.clone()), table.clone()),
                ));
                items.push(menu_item(
                    "Copy Name",
                    Lucide::Copy,
                    entity,
                    copy_name_action(table.name.clone()),
                ));
                items.push(menu_item(
                    "Refresh",
                    Lucide::RefreshCw,
                    entity,
                    refresh_action((
                        *connection_id,
                        CatalogScope::Details(TableKey::from_ref(Some(database.clone()), table)),
                    )),
                ));
            } else if selected_tables.is_none() {
                items.push(menu_item(
                    "Select first 100 rows",
                    Lucide::Play,
                    entity,
                    select_table_action(*connection_id, Some(database.clone()), table.clone()),
                ));
                items.push(menu_item(
                    "Copy Name",
                    Lucide::Copy,
                    entity,
                    copy_name_action(table.name.clone()),
                ));
            }
        }
        NodeKind::Routine {
            connection_id,
            database,
            routine,
        } => {
            if !row.document {
                items.push(menu_item(
                    "Show Definition / DDL",
                    Lucide::FileCode,
                    entity,
                    show_routine_definition_action(
                        *connection_id,
                        Some(database.clone()),
                        routine.clone(),
                    ),
                ));
            }
            items.push(menu_item(
                "Copy Name",
                Lucide::Copy,
                entity,
                copy_name_action(routine.name.clone()),
            ));
            items.push(menu_item(
                "Refresh",
                Lucide::RefreshCw,
                entity,
                refresh_action((
                    *connection_id,
                    CatalogScope::Routines {
                        database: Some(database.clone()),
                    },
                )),
            ));
        }
        NodeKind::Sequence { sequence, .. } => {
            items.push(menu_item(
                "Copy Name",
                Lucide::Copy,
                entity,
                copy_name_action(sequence.name.clone()),
            ));
        }
        NodeKind::Index { index, .. } => {
            items.push(menu_item(
                "Copy Name",
                Lucide::Copy,
                entity,
                copy_name_action(index.name.clone()),
            ));
        }
        NodeKind::ForeignKey { foreign_key, .. } => {
            items.push(menu_item(
                "Copy Name",
                Lucide::Copy,
                entity,
                copy_name_action(foreign_key.name.clone()),
            ));
        }
        NodeKind::Trigger { trigger, .. } => {
            items.push(menu_item(
                "Copy Name",
                Lucide::Copy,
                entity,
                copy_name_action(trigger.name.clone()),
            ));
        }
        NodeKind::Column {
            connection_id,
            name,
            ..
        } => {
            if !row.document {
                items.push(menu_item(
                    "Insert name",
                    Lucide::Plus,
                    entity,
                    insert_column_action(*connection_id, name.clone()),
                ));
            }
        }
        NodeKind::Namespace {
            connection_id,
            name,
            ..
        } => {
            items.push(menu_item(
                format!("Open Terminal ({name})"),
                Lucide::SquareTerminal,
                entity,
                open_terminal_action(*connection_id, Some(name.clone()), false),
            ));
        }
        NodeKind::Resource {
            connection_id,
            summary,
        } => {
            if matches!(
                summary.reference.kind,
                ResourceKind::Pod | ResourceKind::Deployment
            ) {
                items.push(menu_item(
                    "View Logs",
                    Lucide::FileCode,
                    entity,
                    resource_logs_action(*connection_id, summary.clone()),
                ));
            }
            items.push(menu_item(
                "Inspect (YAML / Describe)",
                Lucide::FileSearch,
                entity,
                inspect_resource_action(*connection_id, summary.reference.clone()),
            ));
            items.push(PopupMenuItem::separator());
            items.push(menu_item(
                "Copy Name",
                Lucide::Copy,
                entity,
                copy_name_action(summary.reference.name.clone()),
            ));
            let scope = match &summary.reference.namespace {
                Some(namespace) => CatalogScope::ResourceKind {
                    namespace: namespace.clone(),
                    kind: summary.reference.kind.clone(),
                },
                None => CatalogScope::ResourceRoots,
            };
            items.push(menu_item(
                "Refresh",
                Lucide::RefreshCw,
                entity,
                refresh_action((*connection_id, scope)),
            ));
        }
        NodeKind::ServerObjectsFolder { connection_id } => {
            items.push(menu_item(
                "Refresh",
                Lucide::RefreshCw,
                entity,
                refresh_server_objects_action(*connection_id),
            ));
        }
        NodeKind::AdminFolder {
            connection_id,
            database,
            kind,
            ..
        } => {
            if *kind == AdminObjectKind::Roles && !read_only && !row.document {
                items.push(menu_item(
                    "New Role…",
                    Lucide::Plus,
                    entity,
                    open_role_action(*connection_id, None),
                ));
            }
            items.push(menu_item(
                "Refresh",
                Lucide::RefreshCw,
                entity,
                refresh_action((
                    *connection_id,
                    CatalogScope::AdminObjects {
                        database: database.clone(),
                        kind: *kind,
                    },
                )),
            ));
        }
        NodeKind::AdminObject {
            connection_id,
            database,
            kind,
            object,
        } => {
            match object {
                AdminObject::Role(role) => {
                    if !row.document {
                        if read_only || role.is_system {
                            items.push(menu_item(
                                "Inspect Role…",
                                Lucide::Eye,
                                entity,
                                open_role_action(*connection_id, Some(role.name.clone())),
                            ));
                        } else {
                            items.push(menu_item(
                                "Modify Role…",
                                Lucide::SquarePen,
                                entity,
                                open_role_action(*connection_id, Some(role.name.clone())),
                            ));
                        }
                    }
                    items.push(menu_item(
                        "Copy Name",
                        Lucide::Copy,
                        entity,
                        copy_name_action(role.name.clone()),
                    ));
                }
                AdminObject::Principal(principal) => {
                    items.push(menu_item(
                        "Inspect…",
                        Lucide::FileSearch,
                        entity,
                        inspect_principal_action(
                            *connection_id,
                            database.clone(),
                            *kind,
                            principal.clone(),
                        ),
                    ));
                    items.push(menu_item(
                        "Copy Name",
                        Lucide::Copy,
                        entity,
                        copy_name_action(principal.name.clone()),
                    ));
                }
                AdminObject::Tablespace(tablespace) => {
                    items.push(menu_item(
                        "Copy Name",
                        Lucide::Copy,
                        entity,
                        copy_name_action(tablespace.name.clone()),
                    ));
                }
                AdminObject::LinkedServer(server) => {
                    items.push(menu_item(
                        "Copy Name",
                        Lucide::Copy,
                        entity,
                        copy_name_action(server.name.clone()),
                    ));
                }
            }
            items.push(menu_item(
                "Refresh",
                Lucide::RefreshCw,
                entity,
                refresh_action((
                    *connection_id,
                    CatalogScope::AdminObjects {
                        database: database.clone(),
                        kind: *kind,
                    },
                )),
            ));
        }
        NodeKind::InlineError {
            connection_id,
            retry_scope,
            ..
        } => {
            items.push(menu_item(
                "Retry",
                Lucide::RefreshCw,
                entity,
                refresh_action((*connection_id, retry_scope.clone())),
            ));
        }
        _ => {
            if let Some(scope) = refresh_scope(row) {
                items.push(menu_item(
                    "Refresh",
                    Lucide::RefreshCw,
                    entity,
                    refresh_action(scope),
                ));
            }
        }
    }
    if !row.document {
        if let Some(ids) = selected_tables {
            if let Some((connection_id, database, _)) = show_diagram_target(row) {
                items.push(menu_item(
                    format!("Show Diagram ({} selected tables)", ids.len()),
                    Lucide::Network,
                    entity,
                    show_diagram_action(connection_id, database, DiagramScope::tables(ids)),
                ));
            }
        } else if let Some((connection_id, database, scope)) = show_diagram_target(row) {
            items.push(menu_item(
                "Show Diagram...",
                Lucide::Network,
                entity,
                show_diagram_action(connection_id, database, scope),
            ));
        }
    }
    items
}

fn menu_item(
    label: impl Into<SharedString>,
    icon: Lucide,
    entity: &WeakEntity<ObjectExplorer>,
    action: RowAction,
) -> PopupMenuItem {
    let entity = entity.clone();
    PopupMenuItem::new(label)
        .icon(icon)
        .on_click(move |_, window, cx| {
            let action = action.clone();
            let _ = entity.update(cx, |this, cx| action(this, window, cx));
        })
}

#[cfg(test)]
mod tests {
    use gpui_kit::WeakEntity;
    use gpui_kit::component::menu::PopupMenuItem;
    use kestrel_core::{
        AdminObject, AdminObjectKind, AuthMethod, ConnectionProfile, DiagramScope, Environment,
        LinkedServerInfo, PrincipalInfo, RoleAttributes, RoleInfo, SecretKey, ServiceKind,
        TablespaceInfo,
    };
    use uuid::Uuid;

    use super::{
        context_items, format_row_count, format_row_count_commas, has_context_menu, row_actions,
        row_estimate_tooltip_for, show_diagram_target, show_diagram_target_kind,
    };
    use crate::connections::ConnectionStatus;
    use crate::explorer::{ExplorerRow, NodeId, NodeKind, ObjectExplorer, TableRef};

    #[test]
    fn row_counts_use_compact_suffixes_and_promote_on_rounding() {
        for (count, expected) in [
            (0, "0"),
            (505, "505"),
            (999, "999"),
            (1_249, "1.2K"),
            (64_000, "64K"),
            (999_950, "1M"),
            (1_812_345, "1.8M"),
            (12_000_000, "12M"),
            (3_400_000_000, "3.4B"),
            (3_420_000_000, "3.4B"),
        ] {
            assert_eq!(format_row_count(count), expected, "count {count}");
        }
        assert_eq!(format_row_count_commas(1_812_345), "1,812,345");
        assert_eq!(
            row_estimate_tooltip_for(1_812_345, false),
            "≈ 1,812,345 rows (estimate)"
        );
        assert_eq!(
            row_estimate_tooltip_for(12_430, true),
            "≈ 12,430 documents (estimate)"
        );
    }

    #[test]
    fn show_diagram_scope_mapping_matches_sql_tree_nodes() {
        let connection_id = Uuid::new_v4();

        let database = NodeKind::Database {
            connection_id,
            name: "app".to_string(),
            is_default: true,
        };
        assert_eq!(
            show_diagram_target_kind(&database),
            Some((
                connection_id,
                Some("app".to_string()),
                DiagramScope::Database
            ))
        );

        let schema = NodeKind::Schema {
            connection_id,
            database: "app".to_string(),
            name: "public".to_string(),
        };
        assert_eq!(
            show_diagram_target_kind(&schema),
            Some((
                connection_id,
                Some("app".to_string()),
                DiagramScope::Schema("public".to_string())
            ))
        );

        let empty_schema = NodeKind::Schema {
            connection_id,
            database: "app".to_string(),
            name: String::new(),
        };
        assert_eq!(
            show_diagram_target_kind(&empty_schema),
            Some((
                connection_id,
                Some("app".to_string()),
                DiagramScope::Database
            ))
        );

        let tables = NodeKind::TablesFolder {
            connection_id,
            database: "app".to_string(),
            schema: "sales".to_string(),
            count: 3,
        };
        assert_eq!(
            show_diagram_target_kind(&tables),
            Some((
                connection_id,
                Some("app".to_string()),
                DiagramScope::Schema("sales".to_string())
            ))
        );

        let schema_less_tables = NodeKind::TablesFolder {
            connection_id,
            database: "app".to_string(),
            schema: String::new(),
            count: 1,
        };
        assert_eq!(
            show_diagram_target_kind(&schema_less_tables),
            Some((
                connection_id,
                Some("app".to_string()),
                DiagramScope::Database
            ))
        );

        let table = NodeKind::Relation {
            connection_id,
            database: "app".to_string(),
            table: TableRef {
                schema: Some("public".to_string()),
                name: "users".to_string(),
                kind: "table".to_string(),

                row_estimate: None,
            },
            is_view: false,
        };
        let (id, database, scope) = show_diagram_target_kind(&table).expect("tables can diagram");
        assert_eq!(id, connection_id);
        assert_eq!(database.as_deref(), Some("app"));
        assert_eq!(
            scope,
            DiagramScope::Table(kestrel_core::TableId {
                schema: "public".to_string(),
                name: "users".to_string(),
            })
        );

        let view = NodeKind::Relation {
            connection_id,
            database: "app".to_string(),
            table: TableRef {
                schema: Some("public".to_string()),
                name: "active_users".to_string(),
                kind: "view".to_string(),

                row_estimate: None,
            },
            is_view: true,
        };
        assert_eq!(show_diagram_target_kind(&view), None);
    }

    fn row_for(id: NodeId, kind: NodeKind) -> ExplorerRow {
        ExplorerRow {
            id,
            depth: 0,
            kind,
            expandable: true,
            expanded: false,
            loading: false,
            badge: None,
            secondary_text: None,
            show_environment: false,
            color: None,
            match_range: None,
            document: false,
        }
    }

    fn document_row_for(id: NodeId, kind: NodeKind) -> ExplorerRow {
        let mut row = row_for(id, kind);
        row.document = true;
        row
    }

    #[test]
    fn document_rows_hide_sql_only_actions_and_diagram_targets() {
        let profile = ConnectionProfile::new(
            "Mongo",
            ServiceKind::MongoDb,
            Environment::Dev,
            "localhost",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        let id = profile.id;

        let connection = document_row_for(
            NodeId::connection(id),
            NodeKind::Connection {
                profile: profile.clone(),
                status: ConnectionStatus::Ready,
                has_live_session: true,
            },
        );
        let labels = item_labels(&connection, false);
        assert!(labels.contains(&"Refresh catalog".to_string()));
        assert!(labels.contains(&"Delete connection".to_string()));
        assert!(
            labels.contains(&"Choose visible databases…".to_string()),
            "MongoDB supports visible-database selection: {labels:?}"
        );
        assert!(!labels.iter().any(|label| label.contains("console")));
        assert!(!labels.iter().any(|label| label.contains("Diagram")));
        assert!(
            row_actions(&connection, false)
                .iter()
                .all(|action| action.tooltip != "Open console")
        );

        let database = document_row_for(
            NodeId::database(id, "app"),
            NodeKind::Database {
                connection_id: id,
                name: "app".to_string(),
                is_default: true,
            },
        );
        assert_eq!(
            item_labels(&database, false),
            vec!["Refresh", "Copy Name"],
            "MongoDB database menus hide the SQL console and diagram actions"
        );
        assert!(show_diagram_target(&database).is_none());
        assert!(
            row_actions(&database, false)
                .iter()
                .all(|action| action.tooltip != "New console on this database")
        );

        let tables = document_row_for(
            NodeId::tables_folder(id, "app", ""),
            NodeKind::TablesFolder {
                connection_id: id,
                database: "app".to_string(),
                schema: String::new(),
                count: 2,
            },
        );
        assert!(
            !item_labels(&tables, false)
                .iter()
                .any(|label| label.contains("Diagram"))
        );
        assert!(show_diagram_target(&tables).is_none());

        let relation = document_row_for(
            NodeId::relation(id, "app", "", "orders"),
            NodeKind::Relation {
                connection_id: id,
                database: "app".to_string(),
                table: TableRef {
                    schema: None,
                    name: "orders".to_string(),
                    kind: "collection".to_string(),
                    row_estimate: Some(12_430),
                },
                is_view: false,
            },
        );
        assert_eq!(
            item_labels(&relation, false),
            vec!["Open", "Copy Name", "Refresh"]
        );
        assert!(show_diagram_target(&relation).is_none());
        let actions = row_actions(&relation, false);
        let tooltips: Vec<&str> = actions.iter().map(|action| action.tooltip).collect();
        assert_eq!(tooltips, vec!["Open", "Copy name", "Refresh"]);

        // SQL rows keep their SQL-only actions.
        let sql_database = row_for(
            NodeId::database(id, "app"),
            NodeKind::Database {
                connection_id: id,
                name: "app".to_string(),
                is_default: true,
            },
        );
        assert!(show_diagram_target(&sql_database).is_some());
        assert!(
            item_labels(&sql_database, false)
                .iter()
                .any(|label| label.contains("Show Diagram"))
        );
        assert!(
            row_actions(&sql_database, false)
                .iter()
                .any(|action| action.tooltip == "New console on this database")
        );
    }

    fn item_labels(row: &ExplorerRow, read_only: bool) -> Vec<String> {
        let entity = WeakEntity::<ObjectExplorer>::new_invalid();
        context_items(row, &entity, None, read_only)
            .into_iter()
            .filter_map(|item| match item {
                PopupMenuItem::Item { label, .. } => Some(label.to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn kubernetes_connection_and_namespace_menus_offer_terminal_actions() {
        let profile = ConnectionProfile::new(
            "prod-cluster",
            ServiceKind::Kubernetes,
            Environment::Prod,
            "",
            AuthMethod::Kubeconfig {
                path: None,
                context: "prod-cluster".to_string(),
            },
        );
        let id = profile.id;
        let connection = row_for(
            NodeId::connection(id),
            NodeKind::Connection {
                profile,
                status: ConnectionStatus::Ready,
                has_live_session: true,
            },
        );
        let labels = item_labels(&connection, false);
        assert!(
            labels.contains(&"Open Terminal".to_string()),
            "Kubernetes connection menu offers the embedded terminal: {labels:?}"
        );
        assert!(
            labels.contains(&"Open in External Terminal".to_string()),
            "Kubernetes connection menu offers the external terminal: {labels:?}"
        );

        let namespace = row_for(
            NodeId::namespace(id, "payments"),
            NodeKind::Namespace {
                connection_id: id,
                name: "payments".to_string(),
                is_default: false,
            },
        );
        assert!(
            has_context_menu(&namespace),
            "Namespace rows must expose a context menu"
        );
        assert_eq!(
            item_labels(&namespace, false),
            vec!["Open Terminal (payments)".to_string()]
        );

        let sql = ConnectionProfile::new(
            "local",
            ServiceKind::Postgres,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        let sql_row = row_for(
            NodeId::connection(sql.id),
            NodeKind::Connection {
                profile: sql,
                status: ConnectionStatus::Ready,
                has_live_session: true,
            },
        );
        let sql_labels = item_labels(&sql_row, false);
        assert!(
            !sql_labels.iter().any(|label| label.contains("Terminal")),
            "non-Kubernetes connections do not offer terminal actions: {sql_labels:?}"
        );
    }

    #[test]
    fn admin_context_menus_offer_role_principal_and_refresh_actions() {
        let connection_id = Uuid::new_v4();
        let roles_folder = row_for(
            NodeId::admin_folder(connection_id, None, AdminObjectKind::Roles),
            NodeKind::AdminFolder {
                connection_id,
                database: None,
                kind: AdminObjectKind::Roles,
                count: Some(2),
                partial: false,
            },
        );
        assert_eq!(
            item_labels(&roles_folder, false),
            vec!["New Role…", "Refresh"]
        );
        assert_eq!(item_labels(&roles_folder, true), vec!["Refresh"]);

        let role_row = row_for(
            NodeId::admin_object(connection_id, None, AdminObjectKind::Roles, "analyst"),
            NodeKind::AdminObject {
                connection_id,
                database: None,
                kind: AdminObjectKind::Roles,
                object: AdminObject::Role(RoleInfo {
                    name: "analyst".to_string(),
                    comment: None,
                    attributes: RoleAttributes {
                        can_login: true,
                        ..RoleAttributes::default()
                    },
                    is_system: false,
                }),
            },
        );
        assert_eq!(
            item_labels(&role_row, false),
            vec!["Modify Role…", "Copy Name", "Refresh"]
        );
        assert_eq!(
            item_labels(&role_row, true),
            vec!["Inspect Role…", "Copy Name", "Refresh"]
        );

        let system_role = row_for(
            NodeId::admin_object(connection_id, None, AdminObjectKind::Roles, "pg_monitor"),
            NodeKind::AdminObject {
                connection_id,
                database: None,
                kind: AdminObjectKind::Roles,
                object: AdminObject::Role(RoleInfo {
                    name: "pg_monitor".to_string(),
                    comment: None,
                    attributes: RoleAttributes::default(),
                    is_system: true,
                }),
            },
        );
        assert_eq!(
            item_labels(&system_role, false),
            vec!["Inspect Role…", "Copy Name", "Refresh"]
        );

        let principal_row = row_for(
            NodeId::admin_object(
                connection_id,
                Some("app"),
                AdminObjectKind::DatabasePrincipals,
                "app_user",
            ),
            NodeKind::AdminObject {
                connection_id,
                database: Some("app".to_string()),
                kind: AdminObjectKind::DatabasePrincipals,
                object: AdminObject::Principal(PrincipalInfo {
                    name: "app_user".to_string(),
                    type_code: "S".to_string(),
                    type_desc: "SQL_USER".to_string(),
                    is_role: false,
                    is_fixed: false,
                    is_disabled: false,
                    default_database: None,
                    default_schema: None,
                    login_name: None,
                    owner: None,
                }),
            },
        );
        assert_eq!(
            item_labels(&principal_row, false),
            vec!["Inspect…", "Copy Name", "Refresh"]
        );

        let tablespace_row = row_for(
            NodeId::admin_object(connection_id, None, AdminObjectKind::Tablespaces, "fast"),
            NodeKind::AdminObject {
                connection_id,
                database: None,
                kind: AdminObjectKind::Tablespaces,
                object: AdminObject::Tablespace(TablespaceInfo {
                    name: "fast".to_string(),
                    owner: "postgres".to_string(),
                    location: None,
                    comment: None,
                }),
            },
        );
        assert_eq!(
            item_labels(&tablespace_row, false),
            vec!["Copy Name", "Refresh"]
        );

        let linked_server_row = row_for(
            NodeId::admin_object(
                connection_id,
                None,
                AdminObjectKind::LinkedServers,
                "reporting",
            ),
            NodeKind::AdminObject {
                connection_id,
                database: None,
                kind: AdminObjectKind::LinkedServers,
                object: AdminObject::LinkedServer(LinkedServerInfo {
                    name: "reporting".to_string(),
                    product: None,
                    provider: None,
                    data_source: None,
                    catalog: None,
                }),
            },
        );
        assert_eq!(
            item_labels(&linked_server_row, false),
            vec!["Copy Name", "Refresh"]
        );

        let server_objects = row_for(
            NodeId::server_objects_folder(connection_id),
            NodeKind::ServerObjectsFolder { connection_id },
        );
        assert_eq!(item_labels(&server_objects, false), vec!["Refresh"]);
    }
}
