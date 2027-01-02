//! Production write-query confirmation dialog.
//!
//! Shown before executing a non-read-only statement on a writable production connection. The
//! dialog shows the exact target statement, highlights especially destructive statements and
//! requires an explicit checkbox confirmation before the danger-styled execute button is enabled.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogFooter, DialogId};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::mysql_lex::{MySqlSpanKind, scan_mysql_span};
use kestrel_core::snowflake_lex::scan_snowflake_span;
use kestrel_core::{Dialect, Environment};

use crate::env_style;
use crate::icons::Lucide;
use crate::syntax::highlight_text;

/// Maximum number of bytes of the statement rendered in the SQL preview.
///
/// The full statement is always executed; only the dialog preview is capped.
pub const PREVIEW_LIMIT_BYTES: usize = 64 * 1024;

/// Custom labels for a production confirmation dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProdConfirmLabels {
    /// Dialog title.
    pub title: String,
    /// Primary confirm button label.
    pub confirm_label: String,
}

impl Default for ProdConfirmLabels {
    fn default() -> Self {
        Self {
            title: "Confirm Production Query".to_string(),
            confirm_label: "Execute on Production".to_string(),
        }
    }
}

impl ProdConfirmLabels {
    /// Creates custom labels.
    pub fn new(title: impl Into<String>, confirm_label: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            confirm_label: confirm_label.into(),
        }
    }
}

/// Warning shown for statements that drop or truncate database objects.
pub const DESTRUCTIVE_SQL_WARNING: &str =
    "Destructive DDL/TRUNCATE statement — this cannot be undone.";

/// Warning shown for row-mutating statements without a `WHERE` clause.
pub const MISSING_WHERE_WARNING: &str =
    "UPDATE/DELETE without a WHERE clause may affect every row in the table.";

/// Warning shown for MySQL statements that replace rows with the same key.
pub const REPLACE_ROWS_WARNING: &str =
    "REPLACE deletes existing rows that have the same key before inserting the new ones.";

/// Warning shown for MySQL `RENAME TABLE` statements.
pub const RENAME_TABLE_WARNING: &str =
    "Renaming a table breaks queries and applications that still use the old name.";

/// Builds the SQL preview text and whether the preview was truncated.
pub fn preview_text(sql: &str) -> (String, bool) {
    if sql.len() <= PREVIEW_LIMIT_BYTES {
        return (sql.to_string(), false);
    }
    let mut end = PREVIEW_LIMIT_BYTES;
    while end > 0 && !sql.is_char_boundary(end) {
        end -= 1;
    }
    (sql[..end].to_string(), true)
}

/// Detects especially destructive statements (outside comments and string literals).
///
/// `GRANT` and `REVOKE` statements are skipped: `REVOKE DELETE ON ...` is not an unfiltered
/// `DELETE`, and `GRANT TRUNCATE ON ...` is not a `TRUNCATE`.
pub fn detect_high_risk_warning(sql: &str, dialect: Dialect) -> Option<&'static str> {
    let statements = tokenize_statements(sql, dialect);
    let effective: Vec<Vec<String>> = statements
        .into_iter()
        .filter(|tokens| !matches!(tokens.first().map(String::as_str), Some("GRANT" | "REVOKE")))
        .collect();
    if effective
        .iter()
        .flatten()
        .any(|token| token == "DROP" || token == "TRUNCATE")
    {
        return Some(DESTRUCTIVE_SQL_WARNING);
    }
    if dialect == Dialect::MySql
        && let Some(warning) = effective
            .iter()
            .find_map(|tokens| mysql_statement_warning(tokens))
    {
        return Some(warning);
    }
    let has_unfiltered_write = effective.iter().any(|tokens| {
        let mutates_rows = tokens
            .iter()
            .any(|token| token == "UPDATE" || token == "DELETE");
        mutates_rows && !tokens.iter().any(|token| token == "WHERE")
    });
    has_unfiltered_write.then_some(MISSING_WHERE_WARNING)
}

/// Warning for MySQL statements whose first keyword already tells that existing data is affected.
fn mysql_statement_warning(tokens: &[String]) -> Option<&'static str> {
    // An executable comment such as `/*!50000 REPLACE ... */` starts with a version number.
    let mut words = tokens
        .iter()
        .map(String::as_str)
        .skip_while(|token| token.bytes().all(|byte| byte.is_ascii_digit()));
    match words.next()? {
        "REPLACE" => Some(REPLACE_ROWS_WARNING),
        "LOAD" if words.any(|token| token == "REPLACE") => Some(REPLACE_ROWS_WARNING),
        "RENAME" if matches!(words.next(), Some("TABLE" | "TABLES")) => Some(RENAME_TABLE_WARNING),
        _ => None,
    }
}

/// MySQL counterpart of [`tokenize_statements`]. The body of an executable comment is code.
fn tokenize_mysql_statements(sql: &str) -> Vec<Vec<String>> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut index = 0;
    while let Some(character) = sql[index..].chars().next() {
        match scan_mysql_span(sql.as_bytes(), index) {
            Some(span) if span.kind == MySqlSpanKind::ExecutableComment => {
                current.push(' ');
                index += "/*!".len();
            }
            Some(span) => {
                current.push(' ');
                index = span.end;
            }
            None => {
                if character == ';' {
                    push_statement(&mut statements, &current);
                    current.clear();
                } else {
                    current.push(character);
                }
                index += character.len_utf8();
            }
        }
    }
    push_statement(&mut statements, &current);
    statements
}

fn tokenize_snowflake_statements(sql: &str) -> Vec<Vec<String>> {
    let bytes = sql.as_bytes();
    let mut statements = Vec::new();
    let mut current = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if let Some(span) = scan_snowflake_span(bytes, index) {
            index = span.end;
            continue;
        }
        if bytes[index] == b';' {
            if !current.is_empty() {
                statements.push(std::mem::take(&mut current));
            }
            index += 1;
            continue;
        }
        if bytes[index].is_ascii_alphabetic() || matches!(bytes[index], b'_' | b'$') {
            let start = index;
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'_' | b'$'))
            {
                index += 1;
            }
            current.push(String::from_utf8_lossy(&bytes[start..index]).to_ascii_uppercase());
            continue;
        }
        index += 1;
    }
    if !current.is_empty() {
        statements.push(current);
    }
    statements
}

fn tokenize_statements(sql: &str, dialect: Dialect) -> Vec<Vec<String>> {
    if dialect == Dialect::MySql {
        return tokenize_mysql_statements(sql);
    }
    if dialect == Dialect::Snowflake {
        return tokenize_snowflake_statements(sql);
    }

    let chars: Vec<char> = sql.chars().collect();
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut i = 0;

    while i < chars.len() {
        match chars[i] {
            '-' if chars.get(i + 1) == Some(&'-') => {
                i += 2;
                while i < chars.len() && chars[i] != '\n' && chars[i] != '\r' {
                    i += 1;
                }
                current.push(' ');
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                let mut depth = 1usize;
                while i < chars.len() && depth > 0 {
                    if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                        depth += 1;
                        i += 2;
                    } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                current.push(' ');
            }
            '\'' | '"' => {
                let quote = chars[i];
                i += 1;
                while i < chars.len() {
                    if chars[i] == quote {
                        if chars.get(i + 1) == Some(&quote) {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                current.push(' ');
            }
            '[' if dialect == Dialect::TSql => {
                i += 1;
                while i < chars.len() {
                    if chars[i] == ']' {
                        if chars.get(i + 1) == Some(&']') {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                current.push(' ');
            }
            '$' if dialect == Dialect::Postgres => {
                if let Some((delimiter, rest_start)) = dollar_quote_delimiter(&chars, i) {
                    let mut cursor = rest_start;
                    let mut closed = false;
                    while cursor + delimiter.len() <= chars.len() {
                        if chars.get(cursor..cursor + delimiter.len()) == Some(delimiter.as_slice())
                        {
                            cursor += delimiter.len();
                            closed = true;
                            break;
                        }
                        cursor += 1;
                    }
                    i = if closed { cursor } else { chars.len() };
                    current.push(' ');
                } else {
                    current.push('$');
                    i += 1;
                }
            }
            ';' => {
                push_statement(&mut statements, &current);
                current.clear();
                i += 1;
            }
            current_char => {
                current.push(current_char);
                i += 1;
            }
        }
    }
    push_statement(&mut statements, &current);
    statements
}

fn dollar_quote_delimiter(chars: &[char], start: usize) -> Option<(Vec<char>, usize)> {
    if chars.get(start) != Some(&'$') {
        return None;
    }
    match chars.get(start + 1) {
        Some('$') => Some((chars[start..start + 2].to_vec(), start + 2)),
        Some(&next) if next.is_alphabetic() || next == '_' => {
            let mut cursor = start + 2;
            while let Some(&current) = chars.get(cursor) {
                if current.is_alphanumeric() || current == '_' {
                    cursor += 1;
                } else {
                    break;
                }
            }
            (chars.get(cursor) == Some(&'$')).then(|| (chars[start..=cursor].to_vec(), cursor + 1))
        }
        _ => None,
    }
}

fn push_statement(statements: &mut Vec<Vec<String>>, text: &str) {
    let tokens: Vec<String> = text
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty())
        .map(str::to_ascii_uppercase)
        .collect();
    if !tokens.is_empty() {
        statements.push(tokens);
    }
}

type ConfirmCallback = Rc<dyn Fn(&mut Window, &mut App)>;

/// Dialog view rendering the production target, write preview and confirmation checkbox.
pub struct ProdQueryConfirmDialogView {
    preview: String,
    preview_truncated: bool,
    warning: Option<String>,
    language: Option<&'static str>,
    connection_name: String,
    database: Option<String>,
    confirmed: bool,
    confirm_label: String,
    on_confirm: ConfirmCallback,
    dialog_id: Option<DialogId>,
}

impl ProdQueryConfirmDialogView {
    /// Builds the SQL-specific production query dialog content.
    pub fn new(
        sql: String,
        dialect: Dialect,
        connection_name: String,
        database: String,
        on_confirm: ConfirmCallback,
        cx: &mut Context<Self>,
    ) -> Self {
        let warning = detect_high_risk_warning(&sql, dialect).map(str::to_string);
        let language = Some(super::dml_preview_dialog::highlight_language(dialect));
        Self::from_write(
            connection_name,
            Some(database),
            sql,
            language,
            warning,
            on_confirm,
            cx,
        )
    }

    /// Builds a generalized production write confirmation dialog with the default confirm label.
    pub fn from_write(
        connection_name: String,
        database: Option<String>,
        preview: String,
        language: Option<&'static str>,
        warning: Option<String>,
        on_confirm: ConfirmCallback,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::from_write_with_labels(
            connection_name,
            database,
            preview,
            language,
            warning,
            ProdConfirmLabels::default(),
            on_confirm,
            cx,
        )
    }

    /// Builds a generalized production write confirmation dialog with custom labels.
    #[allow(clippy::too_many_arguments)]
    pub fn from_write_with_labels(
        connection_name: String,
        database: Option<String>,
        preview: String,
        language: Option<&'static str>,
        warning: Option<String>,
        labels: ProdConfirmLabels,
        on_confirm: ConfirmCallback,
        _cx: &mut Context<Self>,
    ) -> Self {
        let (preview, preview_truncated) = preview_text(&preview);
        Self {
            preview,
            preview_truncated,
            warning,
            language,
            connection_name,
            database,
            confirmed: false,
            confirm_label: labels.confirm_label,
            on_confirm,
            dialog_id: None,
        }
    }

    fn close(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.dialog_id {
            Some(id) => window.close_dialog_by_id(id, cx),
            None => window.close_dialog(cx),
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.confirmed {
            return;
        }
        let callback = self.on_confirm.clone();
        self.close(window, cx);
        callback(window, cx);
    }
}

impl Render for ProdQueryConfirmDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let preview_body: AnyElement = match self.language {
            Some(language) => div()
                .child(highlight_text(&self.preview, language, &theme))
                .into_any_element(),
            None => div().child(self.preview.clone()).into_any_element(),
        };

        v_flex()
            .id("prod-query-confirm-dialog")
            .debug_selector(|| "prod-query-confirm-dialog".to_string())
            .w_full()
            .min_w_0()
            .gap_3()
            .child(
                h_flex()
                    .id("prod-query-target")
                    .debug_selector(|| "prod-query-target".to_string())
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .p_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.danger.opacity(0.5))
                    .bg(theme.danger.opacity(0.06))
                    .child(env_style::tag(Environment::Prod))
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(theme.foreground)
                            .child(self.connection_name.clone()),
                    )
                    .when_some(self.database.clone(), |this, database| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("/"),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.foreground)
                                .child(database),
                        )
                    }),
            )
            .when_some(self.warning.clone(), |this, warning| {
                this.child(
                    h_flex()
                        .id("prod-query-high-risk")
                        .debug_selector(|| "prod-query-high-risk".to_string())
                        .gap_2()
                        .items_start()
                        .p_3()
                        .rounded(theme.radius)
                        .bg(theme.danger.opacity(0.15))
                        .border_1()
                        .border_color(theme.danger)
                        .child(
                            Icon::from(Lucide::TriangleAlert)
                                .small()
                                .text_color(theme.danger),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.danger)
                                .child(warning),
                        ),
                )
            })
            .child(
                div()
                    .id("prod-query-sql")
                    .debug_selector(|| "prod-query-sql".to_string())
                    .w_full()
                    .min_w_0()
                    .max_h(px(340.))
                    .overflow_y_scroll()
                    .overflow_x_scroll()
                    .p_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.35))
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .child(preview_body),
            )
            .when(self.preview_truncated, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "Preview truncated to the first {} KiB — the full statement will be executed.",
                            PREVIEW_LIMIT_BYTES / 1024
                        )),
                )
            })
            .child(
                v_flex()
                    .gap_1()
                    .p_3()
                    .rounded(theme.radius)
                    .bg(theme.danger.opacity(0.08))
                    .border_1()
                    .border_color(theme.danger)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.danger)
                            .child("Writes are enabled on a production connection."),
                    )
                    .child(
                        Checkbox::new("prod-query-confirm")
                            .checked(self.confirmed)
                            .label(
                                env_style::write_confirmation_label(Environment::Prod)
                                    .unwrap_or("I understand writes affect production"),
                            )
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.confirmed = *checked;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                DialogFooter::new()
                    .child(
                        Button::new("prod-query-cancel")
                            .debug_selector(|| "prod-query-cancel".to_string())
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(
                        Button::new("prod-query-execute")
                            .debug_selector(|| "prod-query-execute".to_string())
                            .danger()
                            .label(self.confirm_label.clone())
                            .disabled(!self.confirmed)
                            .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx))),
                    ),
            )
    }
}

/// Opens the generalized Production write confirmation dialog.
#[allow(clippy::too_many_arguments)]
pub fn open_prod_write_confirm_dialog(
    connection_name: String,
    database: Option<String>,
    preview: String,
    language: Option<&'static str>,
    warning: Option<String>,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    open_prod_write_confirm_dialog_with_labels(
        connection_name,
        database,
        preview,
        language,
        warning,
        ProdConfirmLabels::default(),
        on_confirm,
        window,
        cx,
    )
}

/// Opens the generalized Production confirmation dialog with custom title/button labels.
#[allow(clippy::too_many_arguments)]
pub fn open_prod_write_confirm_dialog_with_labels(
    connection_name: String,
    database: Option<String>,
    preview: String,
    language: Option<&'static str>,
    warning: Option<String>,
    labels: ProdConfirmLabels,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    let title = labels.title.clone();
    let on_confirm: ConfirmCallback = Rc::new(on_confirm);
    let view = cx.new(|cx| {
        ProdQueryConfirmDialogView::from_write_with_labels(
            connection_name,
            database,
            preview,
            language,
            warning,
            labels,
            on_confirm,
            cx,
        )
    });
    let dialog_view = view.clone();
    let dialog_id = window.open_dialog(cx, move |dialog, _window, cx| {
        let theme = cx.theme().clone();
        dialog
            .title(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Icon::from(Lucide::TriangleAlert)
                            .small()
                            .text_color(theme.danger),
                    )
                    .child(
                        div()
                            .font_semibold()
                            .text_color(theme.danger)
                            .child(title.clone()),
                    ),
            )
            .w(px(520.))
            .child(dialog_view.clone())
    });
    view.update(cx, |this, _| this.dialog_id = Some(dialog_id));
    dialog_id
}

/// Opens the Production write-query confirmation dialog.
#[allow(clippy::too_many_arguments)]
pub fn open_prod_query_confirm_dialog(
    sql: String,
    dialect: Dialect,
    connection_name: String,
    database: String,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    let warning = detect_high_risk_warning(&sql, dialect).map(str::to_string);
    let language = Some(super::dml_preview_dialog::highlight_language(dialect));
    open_prod_write_confirm_dialog(
        connection_name,
        Some(database),
        sql,
        language,
        warning,
        on_confirm,
        window,
        cx,
    )
}

#[cfg(test)]
mod tests {
    use kestrel_core::Dialect;

    use super::{
        DESTRUCTIVE_SQL_WARNING, MISSING_WHERE_WARNING, PREVIEW_LIMIT_BYTES, RENAME_TABLE_WARNING,
        REPLACE_ROWS_WARNING, detect_high_risk_warning, preview_text,
    };

    #[test]
    fn flags_drop_and_truncate_as_destructive() {
        assert_eq!(
            detect_high_risk_warning("TRUNCATE TABLE orders", Dialect::Postgres),
            Some(DESTRUCTIVE_SQL_WARNING)
        );
        assert_eq!(
            detect_high_risk_warning("DROP TABLE users", Dialect::Postgres),
            Some(DESTRUCTIVE_SQL_WARNING)
        );
        assert_eq!(
            detect_high_risk_warning("DROP TABLE users", Dialect::TSql),
            Some(DESTRUCTIVE_SQL_WARNING)
        );
    }

    #[test]
    fn flags_update_or_delete_without_where() {
        assert_eq!(
            detect_high_risk_warning("DELETE FROM users", Dialect::Postgres),
            Some(MISSING_WHERE_WARNING)
        );
        assert_eq!(
            detect_high_risk_warning("UPDATE users SET x = 1", Dialect::Postgres),
            Some(MISSING_WHERE_WARNING)
        );
        assert_eq!(
            detect_high_risk_warning("UPDATE [users] SET [x] = 1", Dialect::TSql),
            Some(MISSING_WHERE_WARNING)
        );
    }

    #[test]
    fn ignores_grant_and_revoke_privilege_statements() {
        assert_eq!(
            detect_high_risk_warning(
                "REVOKE DELETE ON TABLE public.orders FROM app",
                Dialect::Postgres
            ),
            None
        );
        assert_eq!(
            detect_high_risk_warning(
                "GRANT TRUNCATE ON TABLE public.orders TO app",
                Dialect::Postgres
            ),
            None
        );
        assert_eq!(
            detect_high_risk_warning(
                "GRANT SELECT, UPDATE ON TABLE dbo.orders TO app; REVOKE DELETE ON dbo.orders FROM app",
                Dialect::TSql
            ),
            None
        );
        assert_eq!(
            detect_high_risk_warning(
                "GRANT TRUNCATE ON TABLE public.orders TO app; DELETE FROM public.orders",
                Dialect::Postgres
            ),
            Some(MISSING_WHERE_WARNING)
        );
        assert_eq!(
            detect_high_risk_warning(
                "REVOKE DELETE ON TABLE public.orders FROM app; UPDATE public.orders SET x = 1 WHERE id = 1",
                Dialect::Postgres
            ),
            None
        );
    }

    #[test]
    fn ignores_filtered_writes_literals_and_comments() {
        assert_eq!(
            detect_high_risk_warning("UPDATE users SET x = 1 WHERE id = 1", Dialect::Postgres),
            None
        );
        assert_eq!(
            detect_high_risk_warning("DELETE FROM users WHERE id = 1", Dialect::Postgres),
            None
        );
        assert_eq!(
            detect_high_risk_warning("SELECT 'DROP TABLE x'", Dialect::Postgres),
            None
        );
        assert_eq!(
            detect_high_risk_warning("-- DELETE FROM users\nSELECT 1", Dialect::Postgres),
            None
        );
        assert_eq!(
            detect_high_risk_warning("INSERT INTO users (id) VALUES (1)", Dialect::Postgres),
            None
        );
    }

    #[test]
    fn mysql_warnings_follow_mysql_lexical_rules() {
        let warning = |sql: &str| detect_high_risk_warning(sql, Dialect::MySql);
        assert!(warning("DELETE FROM `users`").is_some());
        assert!(warning("/*!50000 DROP TABLE users */").is_some());
        assert!(warning("SELECT 'a\\'; DROP TABLE users; -- '").is_none());
        assert!(warning("SELECT 1 # DROP TABLE users").is_none());
        assert!(warning("DELETE FROM users # WHERE id = 1").is_some());
        assert!(warning("SELECT \"DROP TABLE users\"").is_none());
    }

    #[test]
    fn mysql_warns_about_replaced_rows_and_renamed_tables() {
        let warning = |sql: &str| detect_high_risk_warning(sql, Dialect::MySql);
        for sql in [
            "REPLACE INTO users VALUES (1)",
            "replace users SET id = 1",
            "/*!50000 REPLACE INTO users VALUES (1) */",
            "SELECT 1; REPLACE INTO users VALUES (1)",
            "LOAD DATA INFILE 'x' REPLACE INTO TABLE users",
        ] {
            assert_eq!(warning(sql), Some(REPLACE_ROWS_WARNING), "{sql}");
        }
        assert_eq!(
            warning("RENAME TABLE users TO people"),
            Some(RENAME_TABLE_WARNING)
        );
        assert_eq!(warning("SELECT REPLACE(name, 'a', 'b') FROM users"), None);
        assert_eq!(
            warning("INSERT INTO t VALUES (REPLACE('a', 'b', 'c'))"),
            None
        );
        assert_eq!(warning("LOAD DATA INFILE 'x' INTO TABLE users"), None);
        assert_eq!(warning("RENAME USER a TO b"), None);
    }

    #[test]
    fn preview_caps_large_statements_at_a_char_boundary() {
        assert_eq!(preview_text("SELECT 1"), ("SELECT 1".to_string(), false));

        let large = "é".repeat((PREVIEW_LIMIT_BYTES / 2) + 10);
        let (preview, truncated) = preview_text(&large);
        assert!(truncated);
        assert!(preview.len() <= PREVIEW_LIMIT_BYTES);
        assert!(!preview.is_empty());
    }
}
