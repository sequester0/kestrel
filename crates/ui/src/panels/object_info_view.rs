//! SSMS-style Quick Object Info view for a table or view.
//!
//! [`ObjectInfoView`] renders the details returned by `SqlProvider::describe_object`: the object
//! header, columns, indexes, outgoing foreign keys and incoming references. Related table links
//! emit [`ObjectInfoEvent::InspectObject`] so the owning panel can inspect the clicked object.

use std::sync::Arc;

use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    Dialect, ObjectColumn, ObjectDetails, quote_clickhouse_ident, quote_ident, quote_mysql_ident,
    quote_tsql_ident,
};

use crate::icons::Lucide;

/// Current state of an object inspection request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectInfoState {
    /// Details for `name` are being fetched.
    Loading {
        /// Object name shown in the loading message.
        name: String,
    },
    /// Details for `name` could not be loaded.
    Error {
        /// Object name that was requested.
        name: String,
        /// Error reported by the provider.
        message: String,
    },
    /// Details for the inspected object.
    Ready(Arc<ObjectDetails>),
}

/// Events emitted by [`ObjectInfoView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectInfoEvent {
    /// The user clicked a related table link for `name`.
    InspectObject(String),
}

/// Quick Object Info panel content for one database object.
pub struct ObjectInfoView {
    state: ObjectInfoState,
    dialect: Dialect,
    focus_handle: FocusHandle,
}

impl ObjectInfoView {
    /// Creates a view in the loading state for `name` using `dialect` for related-object links.
    pub fn new(name: impl Into<String>, dialect: Dialect, cx: &mut Context<Self>) -> Self {
        Self {
            state: ObjectInfoState::Loading { name: name.into() },
            dialect,
            focus_handle: cx.focus_handle(),
        }
    }

    /// Replaces the state with a loading placeholder for `name`.
    pub fn set_loading(&mut self, name: impl Into<String>, cx: &mut Context<Self>) {
        self.state = ObjectInfoState::Loading { name: name.into() };
        cx.notify();
    }

    /// Shows the error reported while inspecting `name`.
    pub fn set_error(
        &mut self,
        name: impl Into<String>,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.state = ObjectInfoState::Error {
            name: name.into(),
            message: message.into(),
        };
        cx.notify();
    }

    /// Replaces the state with the loaded details.
    pub fn set_details(&mut self, details: Arc<ObjectDetails>, cx: &mut Context<Self>) {
        self.state = ObjectInfoState::Ready(details);
        cx.notify();
    }

    /// Current inspection state.
    pub fn state(&self) -> &ObjectInfoState {
        &self.state
    }

    /// Whether this view or one of its descendants has focus.
    pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.contains_focused(window, cx)
    }

    /// Focuses the info view.
    pub fn focus_view(&self, window: &mut Window, cx: &mut App) {
        self.focus_handle.focus(window, cx);
    }

    fn render_details(
        &self,
        details: &ObjectDetails,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut body = v_flex()
            .w_full()
            .min_w_0()
            .gap_3()
            .p_3()
            .child(render_columns(details, theme));
        if !details.indexes.is_empty() {
            body = body.child(render_indexes(details, theme));
        }
        if !details.foreign_keys.is_empty() {
            body = body.child(render_foreign_keys(details, theme, self.dialect, cx));
        }
        if !details.referenced_by.is_empty() {
            body = body.child(render_referenced_by(details, theme, self.dialect, cx));
        }

        v_flex()
            .id("object-info-scroll")
            .test_support()
            .debug_selector(|| "object-info-scroll".to_string())
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .child(render_header(details, theme))
            .child(body)
            .into_any_element()
    }
}

impl Focusable for ObjectInfoView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ObjectInfoEvent> for ObjectInfoView {}

impl Render for ObjectInfoView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let content: AnyElement = match &self.state {
            ObjectInfoState::Loading { name } => render_loading(name, &theme),
            ObjectInfoState::Error { name, message } => render_error(name, message, &theme),
            ObjectInfoState::Ready(details) => self.render_details(details, &theme, cx),
        };

        v_flex()
            .id("object-info-view")
            .debug_selector(|| "object-info-view".to_string())
            .key_context("ObjectInfoView")
            .track_focus(&self.focus_handle)
            .size_full()
            .min_h_0()
            .min_w_0()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(content)
    }
}

fn qualified_name(schema: &str, name: &str) -> String {
    if schema.trim().is_empty() {
        name.to_string()
    } else {
        format!("{schema}.{name}")
    }
}

/// Builds a dialect-quoted `schema.name` target that preserves mixed case and spaces.
fn quoted_target(schema: &str, name: &str, dialect: Dialect) -> String {
    let quote = |part: &str| match dialect {
        Dialect::Postgres => quote_ident(part),
        Dialect::TSql => quote_tsql_ident(part),
        Dialect::MySql => quote_mysql_ident(part),
        Dialect::ClickHouse => quote_clickhouse_ident(part),
    };
    let schema = schema.trim();
    if schema.is_empty() {
        quote(name)
    } else {
        format!("{}.{}", quote(schema), quote(name))
    }
}

fn format_integer(value: u64) -> String {
    let digits = value.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

fn badge(label: impl Into<String>, fg: Hsla, bg: Hsla, border: Hsla) -> Div {
    div()
        .flex_shrink_0()
        .px(px(5.))
        .py(px(1.))
        .rounded(px(4.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_xs()
        .font_medium()
        .line_height(relative(1.25))
        .text_color(fg)
        .child(label.into())
}

fn section_title(theme: &Theme, title: &str, count: usize) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .gap_1p5()
        .child(
            div()
                .text_xs()
                .font_semibold()
                .text_color(theme.muted_foreground)
                .child(title.to_string()),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground.opacity(0.75))
                .child(count.to_string()),
        )
}

fn render_loading(name: &str, theme: &Theme) -> AnyElement {
    v_flex()
        .id("object-info-loading")
        .debug_selector(|| "object-info-loading".to_string())
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .p_6()
        .child(Spinner::new().small().color(theme.muted_foreground))
        .child(
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(format!("Inspecting {name}...")),
        )
        .into_any_element()
}

fn render_error(name: &str, message: &str, theme: &Theme) -> AnyElement {
    v_flex()
        .id("object-info-error")
        .debug_selector(|| "object-info-error".to_string())
        .size_full()
        .items_center()
        .justify_center()
        .p_4()
        .child(
            h_flex()
                .w_full()
                .max_w(px(560.))
                .items_start()
                .gap_2()
                .p_3()
                .rounded(theme.radius)
                .bg(theme.danger.opacity(0.08))
                .border_1()
                .border_color(theme.danger.opacity(0.30))
                .child(
                    Icon::from(Lucide::TriangleAlert)
                        .small()
                        .flex_shrink_0()
                        .text_color(theme.danger),
                )
                .child(
                    v_flex()
                        .min_w_0()
                        .gap_1()
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(theme.danger)
                                .child(format!("Could not inspect {name}")),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.danger.opacity(0.85))
                                .child(message.to_string()),
                        ),
                ),
        )
        .into_any_element()
}

fn render_header(details: &ObjectDetails, theme: &Theme) -> AnyElement {
    let kind = if details.kind.trim().is_empty() {
        "object".to_string()
    } else {
        details.kind.clone()
    };
    let mut header = h_flex()
        .id("object-info-header")
        .debug_selector(|| "object-info-header".to_string())
        .w_full()
        .min_w_0()
        .items_center()
        .gap_2()
        .px_3()
        .py_2()
        .bg(theme.secondary.opacity(0.25))
        .border_b_1()
        .border_color(theme.border)
        .child(
            Icon::from(Lucide::Table)
                .small()
                .flex_shrink_0()
                .text_color(theme.muted_foreground),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_sm()
                .font_semibold()
                .text_color(theme.foreground)
                .child(qualified_name(&details.schema, &details.name)),
        )
        .child(badge(
            kind,
            theme.muted_foreground,
            theme.secondary.opacity(0.55),
            theme.border,
        ));
    if let Some(rows) = details.row_estimate {
        header = header.child(badge(
            format!("~{} rows", format_integer(rows)),
            theme.muted_foreground,
            theme.secondary.opacity(0.45),
            theme.border,
        ));
    }
    header.into_any_element()
}

fn column_header(theme: &Theme) -> AnyElement {
    h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .bg(theme.secondary.opacity(0.35))
        .border_b_1()
        .border_color(theme.border)
        .text_xs()
        .font_medium()
        .text_color(theme.muted_foreground)
        .child(h_flex().w(px(50.)).flex_shrink_0())
        .child(div().flex_1().min_w_0().child("Column"))
        .child(div().w(px(140.)).flex_shrink_0().child("Type"))
        .child(div().w(px(72.)).flex_shrink_0().child("Nullable"))
        .child(div().flex_1().min_w_0().child("Default"))
        .into_any_element()
}

fn column_row(index: usize, column: &ObjectColumn, theme: &Theme) -> AnyElement {
    let selector = format!("object-info-column-{index}");
    let badges = h_flex()
        .w(px(50.))
        .flex_shrink_0()
        .items_center()
        .gap_1()
        .when(column.is_pk, |this| {
            this.child(badge(
                "PK",
                theme.primary,
                theme.primary.opacity(0.12),
                theme.primary.opacity(0.30),
            ))
        })
        .when(column.identity, |this| {
            this.child(badge(
                "ID",
                theme.success,
                theme.success.opacity(0.12),
                theme.success.opacity(0.30),
            ))
        });
    let null_badge = if column.nullable {
        badge(
            "NULL",
            theme.muted_foreground,
            theme.secondary.opacity(0.55),
            theme.border,
        )
    } else {
        badge(
            "NOT NULL",
            theme.foreground,
            theme.secondary.opacity(0.75),
            theme.border,
        )
    };

    h_flex()
        .id(selector.clone())
        .test_support()
        .debug_selector(move || selector)
        .w_full()
        .min_w_0()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .when(index % 2 == 1, |this| {
            this.bg(theme.secondary.opacity(0.14))
        })
        .child(badges)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .font_medium()
                .text_color(theme.foreground)
                .child(column.name.clone()),
        )
        .child(
            div()
                .w(px(140.))
                .flex_shrink_0()
                .truncate()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(column.sql_type.clone()),
        )
        .child(
            h_flex()
                .w(px(72.))
                .flex_shrink_0()
                .items_center()
                .child(null_badge),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .text_color(theme.muted_foreground)
                .when_some(column.default.as_ref(), |this, default| {
                    this.child(format!("default: {default}"))
                }),
        )
        .into_any_element()
}

fn render_columns(details: &ObjectDetails, theme: &Theme) -> AnyElement {
    let mut table = v_flex()
        .w_full()
        .min_w_0()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .overflow_hidden()
        .child(column_header(theme));
    if details.columns.is_empty() {
        table = table.child(
            div()
                .px_2()
                .py_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("No columns"),
        );
    } else {
        for (index, column) in details.columns.iter().enumerate() {
            table = table.child(column_row(index, column, theme));
        }
    }

    v_flex()
        .w_full()
        .min_w_0()
        .gap_1p5()
        .child(section_title(theme, "Columns", details.columns.len()))
        .child(table)
        .into_any_element()
}

fn render_indexes(details: &ObjectDetails, theme: &Theme) -> AnyElement {
    let mut table = v_flex()
        .w_full()
        .min_w_0()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .overflow_hidden();
    for (index, object_index) in details.indexes.iter().enumerate() {
        let selector = format!("object-info-index-{index}");
        let mut row = h_flex()
            .id(selector.clone())
            .test_support()
            .debug_selector(move || selector)
            .w_full()
            .min_w_0()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .when(index % 2 == 1, |this| {
                this.bg(theme.secondary.opacity(0.14))
            })
            .child(
                h_flex()
                    .w(px(92.))
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .when(object_index.primary, |this| {
                        this.child(badge(
                            "PK",
                            theme.primary,
                            theme.primary.opacity(0.12),
                            theme.primary.opacity(0.30),
                        ))
                    })
                    .when(object_index.unique, |this| {
                        this.child(badge(
                            "UNIQUE",
                            theme.success,
                            theme.success.opacity(0.12),
                            theme.success.opacity(0.30),
                        ))
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .font_medium()
                    .text_color(theme.foreground)
                    .child(object_index.name.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("({})", object_index.columns.join(", "))),
            );
        if !object_index.included.is_empty() {
            row = row.child(
                div()
                    .flex_shrink_0()
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("INCLUDE ({})", object_index.included.join(", "))),
            );
        }
        table = table.child(row);
    }

    v_flex()
        .w_full()
        .min_w_0()
        .gap_1p5()
        .child(section_title(theme, "Indexes", details.indexes.len()))
        .child(table)
        .into_any_element()
}

fn columns_label(columns: &[String], theme: &Theme) -> AnyElement {
    div()
        .flex_shrink_0()
        .font_family(theme.mono_font_family.clone())
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(format!("({})", columns.join(", ")))
        .into_any_element()
}

fn arrow(theme: &Theme) -> AnyElement {
    div()
        .flex_shrink_0()
        .text_xs()
        .text_color(theme.muted_foreground)
        .child("→")
        .into_any_element()
}

fn link_chip(
    label: String,
    target: String,
    id: (&'static str, usize),
    selector: String,
    theme: &Theme,
    cx: &mut Context<ObjectInfoView>,
) -> AnyElement {
    h_flex()
        .id(id)
        .test_support()
        .debug_selector(move || selector)
        .flex_shrink_0()
        .items_center()
        .cursor_pointer()
        .text_xs()
        .font_semibold()
        .text_color(theme.primary)
        .hover(|this| this.underline())
        .on_click(cx.listener(move |_, _, _, cx| {
            cx.emit(ObjectInfoEvent::InspectObject(target.clone()));
        }))
        .child(label)
        .into_any_element()
}

fn render_foreign_keys(
    details: &ObjectDetails,
    theme: &Theme,
    dialect: Dialect,
    cx: &mut Context<ObjectInfoView>,
) -> AnyElement {
    let mut table = v_flex()
        .w_full()
        .min_w_0()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .overflow_hidden();
    for (index, foreign_key) in details.foreign_keys.iter().enumerate() {
        let selector = format!("object-info-fk-{index}");
        let label = qualified_name(&foreign_key.ref_schema, &foreign_key.ref_table);
        let target = quoted_target(&foreign_key.ref_schema, &foreign_key.ref_table, dialect);
        table = table.child(
            h_flex()
                .id(("object-info-fk", index))
                .test_support()
                .debug_selector(move || selector)
                .w_full()
                .min_w_0()
                .flex_wrap()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .when(index % 2 == 1, |this| {
                    this.bg(theme.secondary.opacity(0.14))
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_medium()
                        .text_color(theme.foreground)
                        .child(foreign_key.name.clone()),
                )
                .child(columns_label(&foreign_key.columns, theme))
                .child(arrow(theme))
                .child(link_chip(
                    label,
                    target,
                    ("object-info-fk-ref", index),
                    format!("object-info-fk-ref-{index}"),
                    theme,
                    cx,
                ))
                .child(columns_label(&foreign_key.ref_columns, theme)),
        );
    }

    v_flex()
        .w_full()
        .min_w_0()
        .gap_1p5()
        .child(section_title(
            theme,
            "Foreign Keys",
            details.foreign_keys.len(),
        ))
        .child(table)
        .into_any_element()
}

fn render_referenced_by(
    details: &ObjectDetails,
    theme: &Theme,
    dialect: Dialect,
    cx: &mut Context<ObjectInfoView>,
) -> AnyElement {
    let mut table = v_flex()
        .w_full()
        .min_w_0()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .overflow_hidden();
    for (index, foreign_key) in details.referenced_by.iter().enumerate() {
        let selector = format!("object-info-referenced-by-{index}");
        let label = qualified_name(&foreign_key.schema, &foreign_key.table);
        let target = quoted_target(&foreign_key.schema, &foreign_key.table, dialect);
        table = table.child(
            h_flex()
                .id(("object-info-referenced-by", index))
                .test_support()
                .debug_selector(move || selector)
                .w_full()
                .min_w_0()
                .flex_wrap()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .when(index % 2 == 1, |this| {
                    this.bg(theme.secondary.opacity(0.14))
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_medium()
                        .text_color(theme.foreground)
                        .child(foreign_key.name.clone()),
                )
                .child(link_chip(
                    label,
                    target,
                    ("object-info-referenced-by-link", index),
                    format!("object-info-referenced-by-link-{index}"),
                    theme,
                    cx,
                ))
                .child(columns_label(&foreign_key.columns, theme))
                .child(arrow(theme))
                .child(columns_label(&foreign_key.ref_columns, theme)),
        );
    }

    v_flex()
        .w_full()
        .min_w_0()
        .gap_1p5()
        .child(section_title(
            theme,
            "Referenced By",
            details.referenced_by.len(),
        ))
        .child(table)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use gpui_kit::component::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Entity, TestAppContext};
    use kestrel_core::{Dialect, ForeignKey, ObjectDetails};

    use super::{ObjectInfoEvent, ObjectInfoView, quoted_target};

    fn details_with_links() -> ObjectDetails {
        ObjectDetails {
            schema: "dbo".to_string(),
            name: "Orders".to_string(),
            kind: "table".to_string(),
            columns: Vec::new(),
            indexes: Vec::new(),
            foreign_keys: vec![ForeignKey {
                name: "fk_orders_account".to_string(),
                schema: "dbo".to_string(),
                table: "Orders".to_string(),
                columns: vec!["account id".to_string()],
                ref_schema: "Sales Schema".to_string(),
                ref_table: "Account \"List\"".to_string(),
                ref_columns: vec!["id".to_string()],
            }],
            referenced_by: vec![ForeignKey {
                name: "fk_lines_order".to_string(),
                schema: "Line Schema".to_string(),
                table: "Order Lines".to_string(),
                columns: vec!["order id".to_string()],
                ref_schema: "dbo".to_string(),
                ref_table: "Orders".to_string(),
                ref_columns: vec!["id".to_string()],
            }],
            row_estimate: None,
            triggers: Vec::new(),
        }
    }

    fn collect_link_targets(cx: &mut TestAppContext, dialect: Dialect) -> Vec<String> {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let details = Arc::new(details_with_links());
        let captured: Rc<RefCell<Option<Entity<ObjectInfoView>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| {
                let mut view = ObjectInfoView::new("dbo.Orders", dialect, cx);
                view.set_details(details.clone(), cx);
                view
            });
            *capture.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = captured
            .borrow_mut()
            .take()
            .expect("object info view built");
        let events = Rc::new(RefCell::new(Vec::new()));
        let events_for_subscription = events.clone();
        let subscription = vcx.update(|_, cx| {
            cx.subscribe(&view, move |_, event: &ObjectInfoEvent, _| {
                let ObjectInfoEvent::InspectObject(target) = event;
                events_for_subscription.borrow_mut().push(target.clone());
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click(("object-info-fk-ref", 0usize), cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.click(("object-info-referenced-by-link", 0usize), cx));
        vcx.run_until_parked();
        drop(subscription);
        events.borrow().clone()
    }

    #[gpui_kit::test]
    fn link_chips_emit_postgres_quoted_targets(cx: &mut TestAppContext) {
        assert_eq!(
            collect_link_targets(cx, Dialect::Postgres),
            vec![
                "\"Sales Schema\".\"Account \"\"List\"\"\"".to_string(),
                "\"Line Schema\".\"Order Lines\"".to_string(),
            ]
        );
    }

    #[gpui_kit::test]
    fn link_chips_emit_tsql_quoted_targets(cx: &mut TestAppContext) {
        assert_eq!(
            collect_link_targets(cx, Dialect::TSql),
            vec![
                "[Sales Schema].[Account \"List\"]".to_string(),
                "[Line Schema].[Order Lines]".to_string(),
            ]
        );
    }

    #[test]
    fn quoted_target_handles_empty_schema() {
        assert_eq!(
            quoted_target("", "Order Lines", Dialect::Postgres),
            "\"Order Lines\""
        );
        assert_eq!(
            quoted_target(" ", "Order]Lines", Dialect::TSql),
            "[Order]]Lines]"
        );
    }
}
