//! SQL console panel: query editor and result table for one connection.
//!
//! The panel borrows its connection from [`ConnectionManager`] instead of owning one: opening a
//! console adds a lease, closing it releases the lease and leaves the live session for the object
//! explorer. Every query runs on the Tokio runtime and reports through a
//! [`CancellationToken`], so a long statement never blocks the UI and can always be cancelled.
//! Read-only state follows the profile and every [`QueryRequest`] carries the session flag.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::dialog::{DialogClose, DialogFooter};
use gpui_kit::component::dock::{BasePanel, Panel as DockPanel, PanelEvent, TitleStyle};
use gpui_kit::component::input::{
    self, Editor, EditorState, GutterDecoration, GutterDecorationCollection, Input,
    InputEditsEvent, InputEvent, InputState, RangeDecoration, RangeDecorationCollection,
    RangeDecorationStyle, RopeExt as _,
};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::resizable::{ResizableState, resizable_panel, v_resizable};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::table::{DataTable, TableEvent};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::export::{write_csv, write_json};
use kestrel_core::{
    AgentFocus, AuthMethod, CancellationToken, CellValue, ConnectionProfile, CoreError, CoreResult,
    CsvOptions, Dialect, EditBatch, EditOutcome, EditTarget, Editability, Environment,
    ExecutionPlan, ExplainMode, ExplainRequest, ObjectDetails, QueryRequest, ServiceKind,
    SingleTableQuery, SqlAssistMode, SqlAssistRequest, SqlAssistResponse, SqlProvider, TableRef,
    TabularResult, compose_filter, key_predicate, parse_single_table_query, quote_clickhouse_ident,
    quote_ident, quote_mysql_ident, quote_tsql_ident, select_preview_dialect,
};
use uuid::Uuid;

use crate::connection_color;
use crate::connections::{
    CatalogScope, ConnectionEvent, ConnectionManager, ConnectionStatus, Loadable,
};
use crate::env_style;
use crate::icons::{Lucide, service_brand_icon};
use crate::islands;
use crate::motion::{fade_in, fade_slide_in, pulse_dot, status_dot};
use crate::panels::object_info_view::{ObjectInfoEvent, ObjectInfoView};
use crate::panels::plan_view::PlanView;
use crate::panels::result_edit::EditBuffer;
use crate::panels::result_table::{
    CopyCell, CopyRow, FkAction, FkHandler, FkLink, FkPair, ResultTable, SetCellNull, StartCellEdit,
};
use crate::panels::row_preview::{RowPreviewState, open_row_preview_dialog};
use crate::panels::sql_completion::{self, ActiveDatabase, SnippetRewind, SqlCompletionProvider};
use crate::panels::sql_execution::{self, QueryExecutionMode};
use crate::panels::sql_snippets;
use crate::runtime;
use crate::session::{OpenedTableSource, ResultSplitOrientation, SavedTab};
use crate::shortcuts;
use crate::state::{AppServices, ProfilesModel, StatusMessage};
use crate::syntax::ensure_languages_registered;

gpui_kit::actions!(
    kestrel_sql,
    [
        RunQuery,
        CancelQuery,
        ExpandSnippet,
        ShowCompletions,
        ShowObjectInfo,
        ResultNavigateBack,
        ResultNavigateForward,
        PreviewForeignKeyRow
    ]
);

/// Deadline for a single statement.
const QUERY_TIMEOUT: Duration = Duration::from_secs(300);

/// Height of the single-row SQL console toolbar.
const TOOLBAR_HEIGHT: Pixels = px(40.);

/// Default height of the result pane below the SQL editor.
const DEFAULT_RESULT_HEIGHT: Pixels = px(220.);

/// Minimum height of either side of the editor/result split.
const MIN_SPLIT_PANE_HEIGHT: Pixels = px(40.);

/// Page size presets offered by the toolbar dropdown (`None` fetches all rows).
const PAGE_SIZE_PRESETS: [Option<usize>; 7] = [
    Some(10),
    Some(100),
    Some(250),
    Some(500),
    Some(1_000),
    Some(5_000),
    None,
];

/// Rows returned by a table preview (`SELECT … LIMIT`).
const PREVIEW_ROWS: usize = 100;

/// Repaint interval that keeps the elapsed-seconds label live.
const TIMER_TICK: Duration = Duration::from_millis(500);

/// Events raised by [`SqlPanel`] so the workspace can track active consoles and titles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlPanelEvent {
    /// The panel left the dock; the tab for this connection can be forgotten.
    Closed(Uuid),
    /// The panel became the active console or received focus.
    Activated,
    /// The user ran a query or asked for object info, possibly from the keyboard while another
    /// tab group was in use.
    ResultsRequested,
    /// The panel's tab title changed and the dock should redraw it.
    TitleChanged,
    /// The persisted console state (text, database, ordinal) changed.
    SessionChanged,
    /// The user asked to open the AI Copilot for the current SQL editor context.
    OpenCopilot {
        /// Editor context to pass to the Copilot.
        focus: AgentFocus,
        /// Optional prompt prefilled or sent immediately.
        prompt: Option<String>,
    },
    /// The user toggled where the workspace docks the result pane.
    ToggleResultOrientation,
}

/// State of the last (or current) query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStatus {
    /// No query has run yet, or the status was dismissed.
    Idle,
    /// A query is running since `started`.
    Running {
        /// When the query was submitted.
        started: Instant,
    },
    /// The last query completed.
    Done {
        /// Wall-clock duration reported by the panel.
        elapsed_ms: u64,
        /// Number of returned rows.
        rows: usize,
        /// Whether the provider stopped at the row limit.
        truncated: bool,
        /// Affected rows for statements without a result set.
        rows_affected: Option<u64>,
    },
    /// The user cancelled the running query.
    Cancelled,
    /// The query failed.
    Error(String),
    /// An execution plan was produced successfully.
    Explained {
        /// Estimated or actual plan mode.
        mode: ExplainMode,
        /// Wall-clock duration reported by the panel.
        elapsed_ms: u64,
    },
}

/// Maximum number of result tabs kept in one SQL console; older clean tabs are dropped.
const MAX_RESULT_TABS: usize = 12;

/// Maximum number of previous/forward views kept in one result tab's navigation history.
const MAX_RESULT_HISTORY: usize = 10;

/// Maximum number of console output log entries kept by one SQL console.
const MAX_OUTPUT_LOG_ENTRIES: usize = 200;

/// One materialized result view owned by a result tab, including its filter bar state.
struct ResultView {
    /// Visible tab label snapshot restored by Back/Forward navigation.
    title: String,
    /// Unfiltered statement this view is based on.
    base_sql: String,
    /// Applied filter expression; empty when unfiltered.
    filter: String,
    /// Executed statement shown in the tab tooltip.
    sql: String,
    /// Parsed single-table source when the statement is filterable.
    source: Option<SingleTableQuery>,
    /// Materialized result shown by this view.
    result: Arc<TabularResult>,
    /// Table entity owning this view's selection, scroll and pending edits.
    table: ResultTable,
    /// Inline `WHERE` filter input owned by this view.
    filter_input: Entity<InputState>,
    /// Number of rows returned by the query.
    rows: usize,
    /// Execution time reported for the query.
    duration_ms: u64,
    /// Database the query ran against.
    database: Option<String>,
    /// Subscriptions on this view's table state and filter input; dropped with the view.
    _subscriptions: Vec<Subscription>,
}

/// One DataGrip-style result tab owning its result views and back/forward navigation history.
struct SqlResultTab {
    /// Monotonic result identifier; also the number shown in the default title.
    id: u64,
    /// Visible tab label, derived from the single-table source when possible.
    title: String,
    /// Whether the tab is kept across new query batches.
    pinned: bool,
    /// Currently displayed result view.
    view: ResultView,
    /// Previous views, oldest first.
    back: Vec<ResultView>,
    /// Views undone by back navigation, next view last.
    forward: Vec<ResultView>,
}

impl SqlResultTab {
    /// Whether any view owned by this tab (including navigation history) has unsaved edits.
    fn has_pending_edits(&self, cx: &App) -> bool {
        self.view.table.pending_edit_count(cx) > 0
            || self
                .back
                .iter()
                .any(|view| view.table.pending_edit_count(cx) > 0)
            || self
                .forward
                .iter()
                .any(|view| view.table.pending_edit_count(cx) > 0)
    }
}

/// Completion status shown for one executed SQL statement in the Output tab.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OutputLogStatus {
    /// Statement completed successfully.
    Success {
        /// Number of rows returned in the result set.
        rows: usize,
        /// Number of rows affected reported by DML statements, when available.
        rows_affected: Option<u64>,
        /// Whether the statement returned tabular columns.
        has_columns: bool,
        /// Wall-clock duration reported by the panel.
        duration_ms: u64,
    },
    /// Statement failed with an error message.
    Error(String),
    /// Statement was cancelled before completing.
    Cancelled,
}

/// Returns the first leading SQL keyword after skipping whitespace and comments.
fn leading_sql_keyword(sql: &str) -> Option<String> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        break;
    }
    let start = i;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    (i > start).then(|| sql[start..i].to_ascii_uppercase())
}

fn is_transaction_or_ddl_command(sql: &str) -> bool {
    matches!(
        leading_sql_keyword(sql).as_deref(),
        Some(
            "BEGIN"
                | "START"
                | "COMMIT"
                | "END"
                | "ROLLBACK"
                | "ABORT"
                | "SAVEPOINT"
                | "RELEASE"
                | "SET"
                | "RESET"
                | "CREATE"
                | "ALTER"
                | "DROP"
                | "TRUNCATE"
                | "GRANT"
                | "REVOKE"
                | "VACUUM"
                | "ANALYZE"
                | "COMMENT"
                | "USE"
                | "CHECKPOINT"
        )
    )
}

fn format_output_success_summary(
    sql: &str,
    rows: usize,
    rows_affected: Option<u64>,
    has_columns: bool,
    duration_ms: u64,
) -> String {
    if has_columns {
        return format!("{rows} rows · {duration_ms} ms");
    }
    match rows_affected {
        Some(0) | None if is_transaction_or_ddl_command(sql) => format!("OK · {duration_ms} ms"),
        Some(1) => format!("1 row affected · {duration_ms} ms"),
        Some(affected) => format!("{affected} rows affected · {duration_ms} ms"),
        None => format!("OK · {duration_ms} ms"),
    }
}

/// One console output log entry recorded when a SQL statement finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OutputLogEntry {
    /// Monotonic entry identifier.
    id: u64,
    /// Local wall-clock time of completion (`HH:MM:SS`).
    timestamp: String,
    /// Database the statement ran against.
    database: Option<String>,
    /// SQL statement executed.
    sql: String,
    /// Completion status and summary.
    status: OutputLogStatus,
}

/// Tab selected in the bottom results pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultTab {
    /// Query result grid.
    Results,
    /// Visual execution plan.
    Plan,
    /// Quick object info for a table or view.
    Info,
    /// Console execution log.
    Output,
}

/// DataGrip-style tab label derived from the parsed source table, or `Result {fallback_num}`.
fn result_tab_title(source: Option<&SingleTableQuery>, fallback_num: u64) -> String {
    match source {
        Some(query) => match query
            .table
            .schema
            .as_deref()
            .filter(|schema| !schema.trim().is_empty())
        {
            Some(schema) => format!("{schema}.{}", query.table.table),
            None => query.table.table.clone(),
        },
        None => format!("Result {fallback_num}"),
    }
}

/// Formats the current UTC wall-clock time as `HH:MM:SS` for console output entries.
fn output_timestamp() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let hours = (seconds / 3600) % 24;
    let minutes = (seconds / 60) % 60;
    let seconds = seconds % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

/// Format the result table is exported as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportFormat {
    Csv,
    Json,
}

/// Connection target captured when a confirmation dialog opens, so confirming cannot execute
/// against a different server than the one the user reviewed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EndpointIdentity {
    kind: ServiceKind,
    host: String,
    port: Option<u16>,
    auth: AuthMethod,
    database: Option<String>,
}

/// Captured target of a production write confirmation, so confirming can never execute a
/// different statement or run against a changed connection/database than the user reviewed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProdQueryTarget {
    sql: String,
    endpoint: EndpointIdentity,
    active_database: Option<String>,
    profile_name: String,
    environment: Environment,
}

impl ExportFormat {
    fn file_name(self) -> &'static str {
        match self {
            Self::Csv => "query.csv",
            Self::Json => "query.json",
        }
    }
}

/// Where the export file picker starts.
fn default_export_dir() -> PathBuf {
    let Some(dirs) = directories::UserDirs::new() else {
        return PathBuf::from(".");
    };
    dirs.download_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| dirs.home_dir().to_path_buf())
}

/// Highlight language used by the SQL editor for a connection kind.
fn sql_editor_language(kind: ServiceKind) -> &'static str {
    match kind {
        ServiceKind::Mssql => "tsql",
        _ => "sql",
    }
}

/// A subtle vertical separator between toolbar groups.
fn toolbar_divider(border: Hsla) -> Div {
    div().w(px(1.)).h(px(16.)).flex_shrink_0().bg(border)
}

/// Bottom accent line for the active result pane tab.
fn active_tab_indicator(theme: &gpui_kit::component::Theme) -> Div {
    div()
        .absolute()
        .left(px(6.))
        .right(px(6.))
        .bottom(px(1.))
        .h(px(2.))
        .rounded_full()
        .bg(theme.primary)
}

fn truncate_reason(reason: &str, max_chars: usize) -> String {
    let first_line = reason.lines().next().unwrap_or(reason);
    let mut text: String = first_line.chars().take(max_chars).collect();
    if first_line.chars().count() > max_chars {
        text.push('…');
    }
    text
}

/// Quotes an optional schema and object name for `describe_object`.
pub(crate) fn quote_object_parts(schema: &str, name: &str, dialect: Dialect) -> String {
    let quote = |part: &str| match dialect {
        Dialect::Postgres => quote_ident(part),
        Dialect::TSql => quote_tsql_ident(part),
        Dialect::MySql => quote_mysql_ident(part),
        Dialect::ClickHouse => quote_clickhouse_ident(part),
    };
    if schema.trim().is_empty() {
        quote(name)
    } else {
        format!("{}.{}", quote(schema), quote(name))
    }
}

fn column_names_match(left: &str, right: &str) -> bool {
    left == right || left.eq_ignore_ascii_case(right)
}

/// Cache/lookup target for the active view's foreign key metadata, if it is resolvable.
fn view_fk_target_key(view: &ResultView, dialect: Dialect) -> Option<(Option<String>, String)> {
    let database = view.database.clone();
    match &view.result.editability {
        Editability::Editable(target) => Some((
            database,
            quote_object_parts(&target.schema, &target.table, dialect),
        )),
        _ => {
            let default_schema = view.result.default_schema.as_deref();
            let name = fk_source_name(view.source.as_ref()?, default_schema, dialect)?;
            Some((database, name))
        }
    }
}

/// Quoted name of the table a result that cannot be edited was read from.
fn fk_source_name(
    source: &SingleTableQuery,
    default_schema: Option<&str>,
    dialect: Dialect,
) -> Option<String> {
    if !source.plain_projection || source.table.database.is_some() {
        return None;
    }
    // A MySQL console may have changed its database, or read a table only it can see.
    if dialect == Dialect::MySql && default_schema.is_none() {
        return None;
    }
    let schema = source.table.schema.as_deref().or(default_schema);
    Some(quote_object_parts(
        schema.unwrap_or(""),
        &source.table.table,
        dialect,
    ))
}

/// Fails unless `definition`, the result of `SHOW CREATE TABLE`, describes a regular table.
///
/// A MySQL temporary table hides the regular one with the same name, and no other name reaches it.
fn ensure_regular_table(definition: &TabularResult, name: &str) -> CoreResult<()> {
    let text = match definition.rows.first().and_then(|row| row.get(1)) {
        Some(CellValue::Text(text)) => text.as_bytes(),
        Some(CellValue::Bytes(bytes)) => &bytes[..],
        _ => &[],
    };
    if text.starts_with(b"CREATE TABLE") {
        return Ok(());
    }
    let reason = if text.starts_with(b"CREATE TEMPORARY") {
        format!("a temporary table hides {name} in this console")
    } else {
        format!("the definition of {name} is unavailable")
    };
    Err(CoreError::Query(format!(
        "Cannot open the referenced row: {reason}"
    )))
}

/// Builds foreign key links for `view` from a described table.
fn fk_links_from_details(view: &ResultView, details: &ObjectDetails) -> Vec<FkLink> {
    let mut base_names: Vec<Option<String>> = Vec::with_capacity(view.result.columns.len());
    let mut sql_types: Vec<Option<String>> = Vec::with_capacity(view.result.columns.len());

    if let Editability::Editable(target) = &view.result.editability {
        for index in 0..view.result.columns.len() {
            let edit_column = target.columns.get(index).and_then(Option::as_ref);
            let base_name = edit_column.map(|column| column.name.clone());
            let sql_type = base_name
                .as_deref()
                .and_then(|name| {
                    details
                        .columns
                        .iter()
                        .find(|column| column_names_match(&column.name, name))
                })
                .map(|column| column.sql_type.clone())
                .or_else(|| edit_column.map(|column| column.sql_type.clone()));
            base_names.push(base_name);
            sql_types.push(sql_type);
        }
    } else {
        for meta in &view.result.columns {
            let matched = details
                .columns
                .iter()
                .find(|column| column_names_match(&column.name, &meta.name));
            if let Some(column) = matched {
                base_names.push(Some(meta.name.clone()));
                sql_types.push(Some(column.sql_type.clone()));
            } else {
                base_names.push(None);
                sql_types.push(meta.type_name.clone());
            }
        }
    }

    let mut links = Vec::new();
    for foreign_key in &details.foreign_keys {
        let mut pairs = Vec::new();
        for (fk_column, ref_column) in foreign_key
            .columns
            .iter()
            .zip(foreign_key.ref_columns.iter())
        {
            let data_col = base_names.iter().position(|name| {
                name.as_deref()
                    .is_some_and(|name| column_names_match(name, fk_column))
            });
            let sql_type = data_col
                .and_then(|index| sql_types.get(index).cloned().flatten())
                .or_else(|| {
                    details
                        .columns
                        .iter()
                        .find(|column| column_names_match(&column.name, fk_column))
                        .map(|column| column.sql_type.clone())
                })
                .unwrap_or_else(|| "text".to_string());
            pairs.push(FkPair {
                data_col,
                ref_col: ref_column.clone(),
                sql_type,
            });
        }
        if pairs.is_empty() {
            continue;
        }
        links.push(FkLink {
            name: foreign_key.name.clone(),
            ref_table: TableRef {
                schema: if foreign_key.ref_schema.trim().is_empty() {
                    None
                } else {
                    Some(foreign_key.ref_schema.clone())
                },
                name: foreign_key.ref_table.clone(),
                kind: "table".to_string(),
                row_estimate: None,
            },
            pairs,
        });
    }
    links
}

fn lock_badge(label: String, tooltip: String, theme: &gpui_kit::component::Theme) -> AnyElement {
    Button::new("sql-edit-lock")
        .ghost()
        .xsmall()
        .compact()
        .tab_stop(false)
        .debug_selector(|| "sql-edit-lock".to_string())
        .text_color(theme.muted_foreground)
        .icon(
            Icon::from(Lucide::Lock)
                .xsmall()
                .text_color(theme.muted_foreground.opacity(0.8)),
        )
        .label(label)
        .tooltip(tooltip)
        .into_any_element()
}

/// Formats a page size for the toolbar (`1,000`, or `All` for no limit).
fn format_page_size(limit: Option<usize>) -> String {
    let Some(rows) = limit else {
        return "All".to_string();
    };
    let digits = rows.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// Writes `result` to `path` in `format`.
fn write_export(path: &Path, format: ExportFormat, result: &TabularResult) -> CoreResult<()> {
    let file = std::fs::File::create(path)?;
    let mut writer = std::io::BufWriter::new(file);
    match format {
        ExportFormat::Csv => write_csv(
            &mut writer,
            result,
            &CsvOptions {
                bom: true,
                ..CsvOptions::default()
            },
        )?,
        ExportFormat::Json => write_json(&mut writer, result)?,
    }
    // `write_csv` flushes its own wrapper, but data buffered here (or by `write_json`) must be
    // written out before the `BufWriter` is dropped so I/O errors cannot disappear.
    writer.flush()?;
    Ok(())
}

/// Per-tab execution session cached for one base SQL provider.
struct ConsoleSession {
    base: Arc<dyn SqlProvider>,
    session: Arc<dyn SqlProvider>,
}

/// A dockable SQL console bound to one connection profile.
pub struct SqlPanel {
    profile: ConnectionProfile,
    /// Database the console runs on; `None` uses the profile's default.
    active_database: Option<String>,
    /// The same active database shared with [`SqlCompletionProvider`].
    active_db_cell: ActiveDatabase,
    /// Positive ordinal shown as `console_{ordinal}` in the tab title.
    console_ordinal: u32,
    /// Table this console was opened to preview; its tab title uses the table name.
    table_source: Option<OpenedTableSource>,
    /// Set once the workspace closes the tab because the profile was deleted.
    missing: bool,
    focus_handle: FocusHandle,
    profiles: Entity<ProfilesModel>,
    /// Session owner shared with the object explorer; the panel never disconnects it.
    connections: Entity<ConnectionManager>,
    /// Per-tab execution sessions keyed by the live base SQL provider.
    console_sessions: Vec<ConsoleSession>,
    editor: Entity<EditorState>,
    /// Persistent vertical split between the SQL editor and the result pane.
    split_state: Entity<ResizableState>,
    /// Persistent horizontal split between the editor island and right-docked result island.
    horizontal_split_state: Entity<ResizableState>,
    /// Current dock orientation mirrored from the workspace for the toolbar toggle icon.
    result_orientation: ResultSplitOrientation,
    /// When true, the result pane and status strip are rendered by the workspace in a separate
    /// island below the console instead of inside this view.
    external_result_pane: bool,
    /// Snippet bodies offered to the completion popup, so selecting one can
    /// rewind the caret to its `$0` marker.
    snippet_rewind: Rc<SnippetRewind>,
    table: ResultTable,
    /// Empty placeholder grid shown when no result tab exists.
    empty_table: ResultTable,
    /// DataGrip-style result tabs owned by this console, oldest first.
    result_tabs: Vec<SqlResultTab>,
    /// Id of the result tab whose grid is currently reflected by `table`/`last_result`.
    active_result_tab_id: Option<u64>,
    /// Monotonic id assigned to the next completed query result.
    next_result_tab_id: u64,
    /// DataGrip-style console execution log shown in the Output tab, oldest first.
    output_log: Vec<OutputLogEntry>,
    /// Monotonic id assigned to the next console output log entry.
    next_output_id: u64,
    /// SQL statement and database currently in flight, used to log cancellation.
    running_sql: Option<(String, Option<String>)>,
    /// Maximum rows requested per query; `None` fetches all rows.
    row_limit: Option<usize>,
    /// Page size currently saved as the default preference.
    default_limit: Option<usize>,
    /// How `Ctrl+Enter` chooses the SQL to execute at the caret.
    execution_mode: QueryExecutionMode,
    /// Outline frame around the SQL statement or subquery that `Ctrl+Enter` will execute.
    execution_frame: RangeDecorationCollection,
    /// Left gutter bar marking the lines of the active execution target (the frame's left edge
    /// at column 0 sits under the gutter clip mask, so this keeps the active block bounded).
    execution_gutter: GutterDecorationCollection,
    /// Last frame applied to the editor, used to skip redundant decoration updates.
    last_execution_frame: Option<(Range<usize>, Hsla)>,
    ai_prompt: Entity<InputState>,
    ai_bar_open: bool,
    ai_running: Option<(CancellationToken, Task<()>)>,
    ai_response: Option<SqlAssistResponse>,
    ai_error: Option<String>,
    read_only_session: bool,
    running: Option<(CancellationToken, Task<()>)>,
    timer: Option<Task<()>>,
    last_result: Option<Arc<TabularResult>>,
    /// Monotonic counter bumped whenever the displayed result or its editability is replaced, so
    /// late submit completions cannot write read-back values into a newer result.
    result_generation: u64,
    /// Database the displayed `last_result` was executed against; submit uses this snapshot even
    /// when the console's active database changes later.
    result_database: Option<String>,
    /// Monotonic counter bumped whenever a navigation request starts or is stopped, so stale
    /// navigation completions cannot overwrite a newer state.
    nav_generation: u64,
    /// Background object metadata cache keyed by `(database, quoted object name)` for FK badges.
    fk_cache: HashMap<(Option<String>, String), Arc<ObjectDetails>>,
    /// FK metadata lookups currently in flight.
    fk_in_flight: HashSet<(Option<String>, String)>,
    /// Monotonic epoch invalidating in-flight FK lookups on endpoint or catalog changes.
    fk_epoch: u64,
    status: RunStatus,
    /// Visual execution plan view; created on demand by the first Explain.
    plan_view: Option<Entity<PlanView>>,
    /// Quick object info view; created on demand by `Alt+F1`.
    info_view: Option<Entity<ObjectInfoView>>,
    /// Monotonic counter bumped whenever a new object inspection starts, so stale replies are
    /// dropped without disturbing `running` or `result_generation`.
    info_generation: u64,
    /// Subscription to related-table link events from `info_view`.
    _info_sub: Option<Subscription>,
    /// Active bottom pane tab (shown once `plan_view` or `info_view` exists).
    result_tab: ResultTab,
    notice: Option<StatusMessage>,
    /// Statement requested before the session was ready; runs on the first `Ready` event.
    pending_query: Option<String>,
    /// Proposed SQL from Copilot waiting for the session; runs through the guardrails on `Ready`.
    pending_proposed_query: Option<String>,
    /// Sequence counters keyed into one-shot entrance animations.
    result_seq: u64,
    error_seq: u64,
    notice_seq: u64,
    banner_seq: u64,
    needs_connect: bool,
    _subscriptions: Vec<Subscription>,
}

impl SqlPanel {
    /// Builds the panel state and leases the connection without touching the network.
    fn build(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        ensure_languages_registered();
        let read_only_session = profile.read_only;
        let active_database = profile.database.clone();
        let active_db_cell: ActiveDatabase = Rc::new(RefCell::new(active_database.clone()));
        let snippet_rewind = Rc::new(SnippetRewind::default());
        let provider = Rc::new(SqlCompletionProvider::new(
            profile.id,
            connections.downgrade(),
            snippet_rewind.clone(),
            active_db_cell.clone(),
            sql_snippets::SqlDialect::from_service_kind(profile.kind),
        ));
        let editor_language = sql_editor_language(profile.kind);
        let editor = cx.new(|cx| {
            let mut editor = EditorState::new(window, cx)
                .language(editor_language)
                .line_number(true)
                .soft_wrap(false);
            let lsp = editor.lsp_mut();
            lsp.completion_provider = Some(provider);
            lsp.completion_menu.max_width = px(440.);
            lsp.set_completion_highlighter(Rc::new(sql_completion::highlight_prefix));
            editor
        });
        let (execution_frame, execution_gutter) = editor.update(cx, |editor, cx| {
            (
                editor.create_range_decorations_collection(Vec::new(), cx),
                editor.create_gutter_decorations_collection(Vec::new(), cx),
            )
        });
        let table = ResultTable::new(Arc::new(TabularResult::empty()), window, cx);
        table.set_read_only(read_only_session, cx);
        let empty_table = table.clone();
        let row_limit = crate::theme::load_sql_page_size();
        let execution_mode = crate::theme::load_sql_execution_mode();
        let ai_prompt = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Ask AI to generate or explain SQL…")
        });
        let focus_handle = cx.focus_handle();
        let split_state = cx.new(|_| ResizableState::default());
        let horizontal_split_state = cx.new(|_| ResizableState::default());

        let mut this = Self {
            active_database,
            active_db_cell,
            console_ordinal: 1,
            table_source: None,
            profile,
            missing: false,
            focus_handle,
            profiles,
            connections: connections.clone(),
            console_sessions: Vec::new(),
            editor,
            split_state,
            horizontal_split_state,
            result_orientation: ResultSplitOrientation::Bottom,
            external_result_pane: false,
            snippet_rewind,
            table,
            empty_table,
            result_tabs: Vec::new(),
            active_result_tab_id: None,
            next_result_tab_id: 1,
            output_log: Vec::new(),
            next_output_id: 1,
            running_sql: None,
            row_limit,
            default_limit: row_limit,
            execution_mode,
            execution_frame,
            execution_gutter,
            last_execution_frame: None,
            ai_prompt,
            ai_bar_open: false,
            ai_running: None,
            ai_response: None,
            ai_error: None,
            read_only_session,
            running: None,
            timer: None,
            last_result: None,
            result_generation: 0,
            result_database: None,
            nav_generation: 0,
            fk_cache: HashMap::new(),
            fk_in_flight: HashSet::new(),
            fk_epoch: 0,
            status: RunStatus::Idle,
            plan_view: None,
            info_view: None,
            info_generation: 0,
            _info_sub: None,
            result_tab: ResultTab::Results,
            notice: None,
            pending_query: None,
            pending_proposed_query: None,
            result_seq: 0,
            error_seq: 0,
            notice_seq: 0,
            banner_seq: 0,
            needs_connect: false,
            _subscriptions: Vec::new(),
        };

        let focus_subscription = cx.on_focus_in(&this.focus_handle, window, |_, _, cx| {
            cx.emit(SqlPanelEvent::Activated);
        });
        this._subscriptions.push(focus_subscription);
        this.subscribe(window, cx);
        this.sync_execution_frame(cx);
        let id = this.profile.id;
        connections.update(cx, |manager, _| manager.add_lease(id));
        this
    }

    /// Opens the session of the active database and warms its table list.
    fn connect(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_active_database(cx);
        self.ensure_active_tables(cx);
    }

    /// Builds the panel and leases the connection from `connections`.
    ///
    /// The panel does not own the session: it adds a lease and asks the manager to connect, so
    /// closing the tab later leaves an explorer-opened connection alive.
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

    /// Builds a lazily restorable console; the first activation connects it.
    ///
    /// The saved text is loaded into the editor without queuing a query, so restoring a console
    /// can never execute SQL on its own.
    #[allow(clippy::too_many_arguments)]
    pub fn restored(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        ordinal: u32,
        database: Option<String>,
        text: String,
        table_source: Option<OpenedTableSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(profile, profiles, connections, window, cx);
        this.console_ordinal = ordinal;
        this.table_source = table_source;
        this.assign_active_database(database);
        this.editor
            .update(cx, |editor, cx| editor.set_value(text, window, cx));
        this.sync_execution_frame(cx);
        this.pending_query = None;
        this.pending_proposed_query = None;
        this.needs_connect = true;
        this
    }

    /// Persisted session description of this console.
    pub fn saved_tab(&self, cx: &App) -> SavedTab {
        SavedTab::Sql {
            connection_id: self.profile.id,
            ordinal: self.console_ordinal,
            database: self.active_database.clone(),
            text: self.editor.read(cx).value().to_string(),
            table_source: self.table_source.clone(),
        }
    }

    /// The profile this panel is bound to.
    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    /// Whether this restored console has not been activated yet and still needs to connect.
    pub fn needs_connect(&self) -> bool {
        self.needs_connect
    }

    /// Moves the result pane and status strip out of the panel into a sibling workspace island.
    pub fn set_external_result_pane(&mut self, external: bool) {
        self.external_result_pane = external;
    }

    /// Persistent resizable state shared between the workspace split and this panel.
    pub fn split_state(&self) -> Entity<ResizableState> {
        self.split_state.clone()
    }

    /// Persistent horizontal resizable state for right-docked results.
    pub fn horizontal_split_state(&self) -> Entity<ResizableState> {
        self.horizontal_split_state.clone()
    }

    /// Mirrors the workspace result dock orientation for the toolbar toggle icon.
    pub fn set_result_orientation(
        &mut self,
        orientation: ResultSplitOrientation,
        cx: &mut Context<Self>,
    ) {
        if self.result_orientation != orientation {
            self.result_orientation = orientation;
            cx.notify();
        }
    }

    /// Current result dock orientation shown by the toolbar toggle.
    pub fn result_orientation(&self) -> ResultSplitOrientation {
        self.result_orientation
    }

    /// Replaces the snapshot shown by the panel after an edit.
    ///
    /// The workspace invalidates the manager session when the connection parameters change, so
    /// the panel only has to pick up the new labels, database and read-only flag. It never opens
    /// a connection from here: selecting a profile in the explorer also calls this method.
    pub fn set_profile(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        let previous_title = self.console_title();
        let previous_kind = self.profile.kind;
        let endpoint_changed = self.profile.kind != profile.kind
            || self.profile.host != profile.host
            || self.profile.port != profile.port
            || self.profile.database != profile.database
            || self.profile.auth != profile.auth
            || self.profile.ssh != profile.ssh;
        self.read_only_session = profile.read_only;
        self.table.set_read_only(profile.read_only, cx);
        self.empty_table.set_read_only(profile.read_only, cx);
        for tab in &self.result_tabs {
            tab.view.table.set_read_only(profile.read_only, cx);
            for view in &tab.back {
                view.table.set_read_only(profile.read_only, cx);
            }
            for view in &tab.forward {
                view.table.set_read_only(profile.read_only, cx);
            }
        }
        if endpoint_changed {
            const REASON: &str = "Connection changed; re-run the query";
            self.cancel_query(cx);
            self.console_sessions.clear();
            self.result_generation = self.result_generation.wrapping_add(1);
            self.clear_fk_cache();
            self.table.invalidate_editing(REASON, cx);
            let active_id = self.active_result_tab_id;
            let mut active_result = None;
            for tab in &mut self.result_tabs {
                tab.view.table.invalidate_editing(REASON, cx);
                tab.view.table.clear_fk_links(cx);
                let mut updated = (*tab.view.result).clone();
                updated.editability = Editability::Unavailable(REASON.to_string());
                let updated = Arc::new(updated);
                tab.view.result = updated.clone();
                tab.back.clear();
                tab.forward.clear();
                if active_id == Some(tab.id) {
                    active_result = Some(updated);
                }
            }
            if let Some(result) = active_result {
                self.last_result = Some(result);
            } else if let Some(result) = self.last_result.as_mut() {
                Arc::make_mut(result).editability = Editability::Unavailable(REASON.to_string());
            }
        } else if profile.read_only {
            self.table.reset_editing_state(cx);
            for tab in &self.result_tabs {
                tab.view.table.reset_editing_state(cx);
                for view in &tab.back {
                    view.table.reset_editing_state(cx);
                }
                for view in &tab.forward {
                    view.table.reset_editing_state(cx);
                }
            }
        }
        // A database the user picked in the tree outlives the edit; otherwise the panel follows
        // the profile's new database.
        let follows_profile =
            self.active_database.is_none() || self.active_database == self.profile.database;
        if follows_profile {
            self.assign_active_database(profile.database.clone());
        }
        self.profile = profile;
        self.missing = false;
        if self.profile.kind != previous_kind {
            let language = sql_editor_language(self.profile.kind);
            let provider = Rc::new(SqlCompletionProvider::new(
                self.profile.id,
                self.connections.downgrade(),
                self.snippet_rewind.clone(),
                self.active_db_cell.clone(),
                sql_snippets::SqlDialect::from_service_kind(self.profile.kind),
            ));
            self.editor.update(cx, |editor, cx| {
                editor.set_highlighter(language, cx);
                editor.lsp_mut().completion_provider = Some(provider);
            });
            self.sync_execution_frame(cx);
        }
        self.ensure_active_tables(cx);
        cx.notify();
        if previous_title != self.console_title() {
            cx.emit(SqlPanelEvent::TitleChanged);
        }
    }

    /// Updates the active database in the panel and in the completion provider's shared cell.
    ///
    /// Switching databases invalidates any in-flight object inspection from the previous database
    /// and closes the info tab so a stale reply can never land on the new database's session.
    fn assign_active_database(&mut self, database: Option<String>) {
        let changed = self.active_database != database;
        *self.active_db_cell.borrow_mut() = database.clone();
        self.active_database = database;
        if changed {
            self.info_generation = self.info_generation.wrapping_add(1);
            self.info_view = None;
            self._info_sub = None;
            if self.result_tab == ResultTab::Info {
                self.result_tab = if self.plan_view.is_some() {
                    ResultTab::Plan
                } else {
                    ResultTab::Results
                };
            }
        }
    }

    /// The database this console runs on, when one was chosen.
    pub fn active_database(&self) -> Option<&str> {
        self.active_database.as_deref()
    }

    /// Tab title of this console, naming its ordinal, profile and non-default database.
    ///
    /// A console opened by previewing a table is titled with the table name instead.
    pub fn console_title(&self) -> String {
        if let Some(source) = &self.table_source {
            return source.name.clone();
        }
        let label = match self.active_database.as_deref() {
            Some(database) if Some(database) != self.profile.database.as_deref() => {
                format!("{} / {database}", self.profile.name)
            }
            _ => self.profile.name.clone(),
        };
        format!("console_{} [{label}]", self.console_ordinal)
    }

    /// The table this console was opened from, when it is a table preview tab.
    pub fn table_source(&self) -> Option<&OpenedTableSource> {
        self.table_source.as_ref()
    }

    /// Marks this console as the preview tab of `source`, or clears it for a manual console.
    pub fn set_table_source(&mut self, source: Option<OpenedTableSource>, cx: &mut Context<Self>) {
        let previous_title = self.console_title();
        self.table_source = source;
        if previous_title != self.console_title() {
            cx.emit(SqlPanelEvent::TitleChanged);
        }
        cx.notify();
    }

    /// Updates the ordinal shown in this console's title, starting at 1 per connection.
    pub fn set_console_ordinal(&mut self, ordinal: u32, cx: &mut Context<Self>) {
        let previous_title = self.console_title();
        self.console_ordinal = ordinal;
        if previous_title != self.console_title() {
            cx.emit(SqlPanelEvent::TitleChanged);
        }
        cx.notify();
    }

    /// Switches the console to `database` and makes sure its session is connected.
    ///
    /// The panel never queries a database through another database's provider: switching to
    /// `score_rp` opens (or reuses) the session of `score_rp`, and the toolbar chip names it.
    pub fn set_active_database(&mut self, database: Option<String>, cx: &mut Context<Self>) {
        let previous_title = self.console_title();
        self.assign_active_database(database);
        self.pending_query = None;
        self.pending_proposed_query = None;
        self.banner_seq = self.banner_seq.wrapping_add(1);
        self.ensure_active_database(cx);
        self.ensure_active_tables(cx);
        cx.notify();
        if previous_title != self.console_title() {
            cx.emit(SqlPanelEvent::TitleChanged);
        }
        cx.emit(SqlPanelEvent::SessionChanged);
    }

    /// Focuses the SQL editor input.
    pub fn focus_editor(&self, window: &mut Window, cx: &mut App) {
        self.editor
            .update(cx, |editor, cx| editor.focus(window, cx));
    }

    /// Whether the query editor has the keyboard focus.
    #[cfg(test)]
    pub(crate) fn editor_focused(&self, window: &Window, cx: &App) -> bool {
        self.editor.read(cx).focus_handle(cx).is_focused(window)
    }

    /// Captures the current SQL editor context for an AI Copilot request.
    pub fn agent_focus(&self, cx: &App) -> AgentFocus {
        let error = match &self.status {
            RunStatus::Error(message) => Some(message.clone()),
            _ => None,
        };
        AgentFocus::Sql {
            connection: self.profile.id,
            database: self.active_database.clone(),
            sql: self.current_sql(cx),
            error,
        }
    }

    /// Endpoint fields of the profile the console is currently bound to.
    fn endpoint_identity(&self) -> EndpointIdentity {
        EndpointIdentity {
            kind: self.profile.kind,
            host: self.profile.host.clone(),
            port: self.profile.port,
            auth: self.profile.auth.clone(),
            database: self.profile.database.clone(),
        }
    }

    /// Focuses the plan view so its tree receives arrow keys immediately.
    fn focus_plan_view(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(plan_view) = self.plan_view.as_ref() {
            plan_view.update(cx, |view, cx| view.focus_view(window, cx));
        }
    }

    /// Effective read-only flag of this console session.
    pub fn is_read_only(&self) -> bool {
        self.read_only_session
    }

    /// Connection status of the session the panel runs on.
    fn session_status(&self, cx: &App) -> ConnectionStatus {
        let manager = self.connections.read(cx);
        match self.active_database.as_deref() {
            Some(database) => manager.database_status(self.profile.id, database),
            None => manager.status(self.profile.id),
        }
    }

    /// Drops cached tab sessions whose base provider is no longer live in the connection
    /// manager, so a disconnect or reconnect retires every stale session for this profile.
    fn prune_stale_sessions(&mut self, cx: &App) {
        let id = self.profile.id;
        let manager = self.connections.read(cx);
        self.console_sessions
            .retain(|entry| manager.has_sql_provider(id, &entry.base));
    }

    /// Returns this tab's execution session for `database`.
    ///
    /// Each tab caches one independent session per base provider so session state such as
    /// temporary tables, open transactions and `SET` options never leaks between tabs. When the
    /// base provider changes after a reconnect, a fresh session is opened lazily.
    fn execution_provider(
        &mut self,
        database: Option<&str>,
        cx: &App,
    ) -> Option<Arc<dyn SqlProvider>> {
        let base = self
            .connections
            .read(cx)
            .sql_for_database(self.profile.id, database)?;
        // A base provider that is no longer held by the connection manager belongs to a closed
        // or reconnected session; drop its cached tab session before adding the new one.
        self.prune_stale_sessions(cx);
        if let Some(entry) = self
            .console_sessions
            .iter()
            .find(|entry| Arc::ptr_eq(&entry.base, &base))
        {
            return Some(entry.session.clone());
        }
        let session = base.clone().open_session().unwrap_or_else(|| base.clone());
        self.console_sessions.push(ConsoleSession {
            base,
            session: session.clone(),
        });
        Some(session)
    }

    /// Opens the session of the active database unless it is already open or opening.
    fn ensure_active_database(&mut self, cx: &mut Context<Self>) {
        let id = self.profile.id;
        let database = self.active_database.clone();
        self.connections.update(cx, |manager, cx| match database {
            Some(database) => manager.ensure_database_connected(id, database, cx),
            None => manager.ensure_connected(id, cx),
        });
    }

    /// Loads the table list of the active database once the console's session is ready.
    ///
    /// Completion and AI schema context only ever read the active database. Calling this on
    /// `StateChanged`, catalog invalidations and profile/database switches keeps that list warm
    /// without ever reconnecting a disconnected session (`load_tables` only requests entries that
    /// were never loaded).
    fn ensure_active_tables(&mut self, cx: &mut Context<Self>) {
        if self.missing || self.session_status(cx) != ConnectionStatus::Ready {
            return;
        }
        let id = self.profile.id;
        let active = self.active_database.clone();
        self.connections.update(cx, |manager, cx| {
            // Warm the database list for the toolbar switcher; `load_databases` only requests
            // entries that were never loaded, so calling it from every readiness check is safe.
            manager.load_databases(id, cx);
            let Some(db) = active.or_else(|| manager.primary_database(id).map(str::to_string))
            else {
                return;
            };
            manager.load_tables(id, Some(db), None, cx);
        });
    }

    /// Loads columns for every table referenced by the SQL around the caret.
    ///
    /// The catalog is read synchronously and `load_columns` skips entries that
    /// are already loading, loaded or failed, so calling this on every edit and
    /// catalog refresh stays idempotent and never reconnects a session.
    fn ensure_referenced_table_columns(&mut self, cx: &mut Context<Self>) {
        if self.missing || self.session_status(cx) != ConnectionStatus::Ready {
            return;
        }
        let (sql, caret) = {
            let editor = self.editor.read(cx);
            (editor.value().to_string(), editor.cursor())
        };
        let references = sql_snippets::referenced_tables(&sql, caret);
        if references.is_empty() {
            return;
        }

        let id = self.profile.id;
        let Some(database) = self.active_database.clone().or_else(|| {
            self.connections
                .read(cx)
                .primary_database(id)
                .map(str::to_string)
        }) else {
            return;
        };
        let matched = {
            let manager = self.connections.read(cx);
            let Some(catalog) = manager.catalog(id) else {
                return;
            };
            let tables = catalog.tables_in_database(&database);
            sql_snippets::match_referenced_tables(&references, &tables)
        };
        if matched.is_empty() {
            return;
        }

        let database = Some(database);
        self.connections.update(cx, |manager, cx| {
            for (table, _alias) in matched {
                manager.load_columns(id, database.clone(), table, cx);
            }
        });
    }

    /// Marks the panel as pointing at a profile that no longer exists.
    pub fn mark_missing(&mut self, cx: &mut Context<Self>) {
        self.missing = true;
        self.stop_query();
        self.set_all_tables_query_running(false, cx);
        self.stop_ai();
        self.ai_bar_open = false;
        self.ai_response = None;
        self.ai_error = None;
        self.status = RunStatus::Idle;
        self.notice = None;
        self.pending_query = None;
        self.pending_proposed_query = None;
        cx.notify();
    }

    /// Writes `sql` into the editor and runs it, or queues it until the session is ready.
    ///
    /// Queuing lets the object explorer and the demo mode submit a statement while the
    /// connection is still opening; the first `Ready` event runs the queued text.
    pub fn run_sql(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.table.is_submitting(cx) {
            return;
        }
        self.table.commit_active_editor(window, cx);
        let pending = self.table.pending_edit_count(cx);
        if pending > 0 {
            self.confirm_discard_edits(sql, true, pending, window, cx);
            return;
        }
        self.run_sql_now(sql, window, cx);
    }

    fn run_sql_now(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        // A new statement replaces whatever is in flight: `run_query` ignores a second call while
        // a query runs, so the previous one has to be cancelled first.
        self.cancel_query(cx);
        self.pending_proposed_query = None;
        self.editor
            .update(cx, |editor, cx| editor.set_value(sql.clone(), window, cx));
        cx.emit(SqlPanelEvent::SessionChanged);

        if self.session_status(cx) == ConnectionStatus::Ready {
            self.pending_query = None;
            self.execute_query_text(sql, window, cx);
        } else {
            self.pending_query = Some(sql);
            // An idle or failed session never becomes ready on its own, so a queued statement
            // would wait forever without reopening it here.
            self.ensure_active_database(cx);
        }
        cx.notify();
    }

    /// Confirms before running another query while pending edits exist.
    fn confirm_discard_edits(
        &mut self,
        sql: String,
        write_editor: bool,
        pending: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _window, _cx| {
            let panel = panel.clone();
            let sql_for_discard = sql.clone();
            dialog
                .title(format!("Discard {pending} unsaved edits?"))
                .w(px(460.))
                .child(
                    div()
                        .text_sm()
                        .child("Running another query will discard the pending cell edits."),
                )
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().trigger(|button| button.label("Cancel")))
                        .child(
                            Button::new("sql-discard-edits-run")
                                .danger()
                                .label("Discard & Run")
                                .on_click(move |_, window, cx| {
                                    let sql_for_discard = sql_for_discard.clone();
                                    let _ = panel.update(cx, |this, cx| {
                                        let provider_available = this
                                            .connections
                                            .read(cx)
                                            .sql_for_database(
                                                this.profile.id,
                                                this.active_database.as_deref(),
                                            )
                                            .is_some();
                                        if !provider_available {
                                            this.report_message(
                                                StatusMessage::error(
                                                    "Not connected — pending edits kept",
                                                ),
                                                cx,
                                            );
                                            return;
                                        }
                                        this.table.reset_editing_state(cx);
                                        if write_editor {
                                            this.run_sql_now(sql_for_discard, window, cx);
                                        } else {
                                            this.execute_query_text(sql_for_discard, window, cx);
                                        }
                                    });
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
    }

    /// Queues `sql` to run as soon as the connection is ready.
    ///
    /// Used by the `KESTREL_DEMO=1` visual verification mode; a regular user never needs it.
    pub fn queue_demo_query(
        &mut self,
        sql: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_sql(sql.into(), window, cx);
    }

    /// Writes `sql` into the editor and runs it through the normal query guardrails.
    ///
    /// Read-only blocking, pending-edit discard confirmation and the production write
    /// confirmation all apply exactly as they do for `Ctrl+Enter`; this never bypasses
    /// [`Self::open_prod_query_confirmation`]. If the session is not ready yet, the statement
    /// waits in `pending_proposed_query` and runs through the same guardrails once `Ready` arrives.
    pub fn run_proposed_sql(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || self.table.is_submitting(cx) || window.has_active_dialog(cx) {
            return;
        }
        self.editor
            .update(cx, |editor, cx| editor.set_value(sql.clone(), window, cx));
        cx.emit(SqlPanelEvent::SessionChanged);
        if self.session_status(cx) == ConnectionStatus::Ready {
            self.pending_proposed_query = None;
            self.run_guarded_sql(sql, window, cx);
        } else {
            self.pending_proposed_query = Some(sql);
            self.ensure_active_database(cx);
            cx.notify();
        }
    }

    /// Whether the SQL editor has no non-whitespace text.
    pub fn editor_is_empty(&self, cx: &App) -> bool {
        self.editor.read(cx).value().trim().is_empty()
    }

    /// Applies the exact same read-only / production-write / pending-edit gate as `run_query`.
    fn run_guarded_sql(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || self.table.is_submitting(cx) || window.has_active_dialog(cx) {
            return;
        }
        self.table.commit_active_editor(window, cx);
        let dialect = self.dialect();
        let is_read_only_sql = kestrel_core::is_read_only_dialect(&sql, dialect);
        if self.is_read_only() && !is_read_only_sql {
            self.report_message(
                StatusMessage::error("Connection is read-only — write statements are blocked"),
                cx,
            );
            return;
        }
        if self.writable_prod() && !is_read_only_sql {
            self.open_prod_query_confirmation(sql, window, cx);
            return;
        }
        let pending = self.table.pending_edit_count(cx);
        if pending > 0 {
            self.confirm_discard_edits(sql, false, pending, window, cx);
            return;
        }
        self.execute_query_text(sql, window, cx);
    }

    /// Previews a relation with the dialect's row-limit syntax and runs it.
    ///
    /// `database` switches the console first, so a table below `score_rp` is previewed against
    /// `score_rp` and not against the database the profile opens on.
    pub fn preview_table(
        &mut self,
        table: &TableRef,
        database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(database) = database {
            self.set_active_database(Some(database), cx);
        }
        self.run_sql(
            select_preview_dialect(table, PREVIEW_ROWS, self.dialect()),
            window,
            cx,
        );
    }

    /// Replaces the editor text with `sql` without executing it.
    pub fn set_editor_text(
        &mut self,
        sql: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sql = sql.into();
        self.editor
            .update(cx, |editor, cx| editor.set_value(sql, window, cx));
        cx.emit(SqlPanelEvent::SessionChanged);
        cx.notify();
    }

    /// Inserts `text` at the editor cursor and focuses the editor.
    pub fn insert_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.insert(text.to_string(), window, cx);
            editor.focus(window, cx);
        });
        cx.notify();
    }

    /// Expands the DataGrip-style snippet trigger before the caret on `Tab`.
    ///
    /// A non-empty selection or a word that is not a trigger propagates the
    /// action, so the editor's normal `IndentInline` behavior still runs.
    fn on_expand_snippet(
        &mut self,
        _: &ExpandSnippet,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let candidate = {
            let editor = self.editor.read(cx);
            if !editor.selected_range().is_empty() {
                None
            } else {
                let cursor = editor.cursor();
                let text = editor.text();
                let row = text.offset_to_point(cursor).row;
                let line_start = text.line_start_offset(row);
                // Strings and block comments may have been opened on an
                // earlier line, so the matcher sees everything before the caret.
                let before_caret = text.slice(0..cursor).to_string();
                sql_snippets::match_trigger(&before_caret).map(|found| (line_start, found))
            }
        };
        let Some((line_start, found)) = candidate else {
            cx.propagate();
            return;
        };

        self.snippet_rewind.clear();
        self.editor.update(cx, |editor, cx| {
            editor.dismiss_lsp_overlays(cx);
            let start = line_start + found.range.start;
            let end = line_start + found.range.end;
            editor.set_selections(vec![(start..end, false)], cx);
            editor.replace(found.text, window, cx);
            let caret = start + found.caret;
            editor.set_selections(vec![(caret..caret, false)], cx);
            editor.focus(window, cx);
        });
        cx.notify();
    }

    /// Opens the completion popup at the caret (`Ctrl+Space`).
    fn on_show_completions(
        &mut self,
        _: &ShowCompletions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor
            .update(cx, |editor, cx| editor.show_completions(window, cx));
    }

    /// Resolves and inspects the selected object name or the identifier at the caret (`Alt+F1`).
    fn on_show_object_info(
        &mut self,
        _: &ShowObjectInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.emit(SqlPanelEvent::ResultsRequested);
        let dialect = self.dialect();
        let candidate = {
            let editor = self.editor.read(cx);
            let selected = editor.selected_value().to_string();
            if kestrel_core::parse_object_name(&selected, dialect).is_some() {
                Some(selected.trim().to_string())
            } else {
                let full_sql = editor.value().to_string();
                let caret = editor.cursor();
                kestrel_core::identifier_at(&full_sql, caret, dialect)
                    .map(|range| full_sql[range].to_string())
            }
        };
        let Some(name) = candidate else {
            self.show_local_notice(
                format!(
                    "Place the caret on a table or view name and press {}",
                    shortcuts::label(shortcuts::SHOW_OBJECT_INFO)
                ),
                cx,
            );
            return;
        };
        self.load_object_info(name, window, cx);
    }

    /// Starts inspecting `name`, replacing any previous request without touching query state.
    fn load_object_info(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.dialect();
        let Some(sql_provider) = self
            .connections
            .read(cx)
            .sql_for_database(self.profile.id, self.active_database.as_deref())
        else {
            self.show_local_notice("Not connected — cannot inspect object", cx);
            return;
        };

        self.info_generation = self.info_generation.wrapping_add(1);
        let generation = self.info_generation;

        if let Some(view) = self.info_view.clone() {
            view.update(cx, |view, cx| view.set_loading(name.clone(), cx));
        } else {
            let view = cx.new(|cx| ObjectInfoView::new(name.clone(), dialect, cx));
            let subscription = cx.subscribe_in(
                &view,
                window,
                |this, _, event: &ObjectInfoEvent, window, cx| match event {
                    ObjectInfoEvent::InspectObject(name) => {
                        this.load_object_info(name.clone(), window, cx);
                    }
                },
            );
            self._info_sub = Some(subscription);
            self.info_view = Some(view);
        }

        self.result_tab = ResultTab::Info;
        self.focus_editor(window, cx);
        if self.notice.take().is_some() {
            self.notice_seq = self.notice_seq.wrapping_add(1);
        }
        cx.notify();

        let request_name = name.clone();
        let describe = runtime::spawn_io(cx, async move {
            sql_provider.describe_object(&request_name).await
        });
        cx.spawn(async move |this, cx| {
            let outcome = describe.await;
            let _ = this.update(cx, |this, cx| {
                if this.info_generation != generation {
                    return;
                }
                let Some(view) = this.info_view.clone() else {
                    return;
                };
                match outcome {
                    Ok(details) => {
                        view.update(cx, |view, cx| view.set_details(Arc::new(details), cx));
                    }
                    Err(err) => {
                        view.update(cx, |view, cx| {
                            view.set_error(name, err.to_string(), cx);
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Closes the Info tab, returning to Plan when present or Results otherwise.
    fn close_info_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.info_view.is_none() {
            return;
        }
        let info_had_focus = self.result_tab == ResultTab::Info
            || self
                .info_view
                .as_ref()
                .is_some_and(|view| view.read(cx).has_focus(window, cx));
        self.info_view = None;
        self._info_sub = None;
        self.info_generation = self.info_generation.wrapping_add(1);
        if self.result_tab == ResultTab::Info {
            self.result_tab = if self.plan_view.is_some() {
                ResultTab::Plan
            } else {
                ResultTab::Results
            };
        }
        if info_had_focus {
            self.focus_editor(window, cx);
        }
        cx.notify();
    }

    /// Rewinds the caret when the completion popup inserted a snippet body.
    ///
    /// The popup leaves the caret at the end of the inserted text; a template
    /// such as `selw` wants it at the `$0` marker instead. The selection is
    /// applied after the current edit finishes, since this callback runs while
    /// the editor is still being updated.
    fn rewind_snippet_caret(&mut self, event: &InputEditsEvent, cx: &mut Context<Self>) {
        let Some((edit, text)) = event.edits().last() else {
            return;
        };
        if edit.start_byte > edit.new_end_byte || edit.new_end_byte > text.len() {
            return;
        }

        let inserted = text.slice(edit.start_byte..edit.new_end_byte).to_string();
        let Some(caret) = self.snippet_rewind.caret_for(&inserted) else {
            return;
        };
        let target = edit.start_byte + caret;
        let editor = self.editor.clone();
        cx.defer(move |cx| {
            editor.update(cx, |editor, cx| {
                editor.set_selections(vec![(target..target, false)], cx);
            });
        });
    }

    /// Outlines the SQL that `Ctrl+Enter` will execute in the editor.
    ///
    /// Whole-script execution and non-empty selections are skipped: the script is the whole
    /// buffer and the selection highlight already shows what will run. The equality guard on
    /// `last_execution_frame` also prevents the editor observer from looping when `set` notifies
    /// the editor.
    fn sync_execution_frame(&mut self, cx: &mut Context<Self>) {
        let next = {
            let editor = self.editor.read(cx);
            let full_sql = editor.value().to_string();
            let selection = editor.selected_range();
            if self.execution_mode == QueryExecutionMode::WholeScript || !selection.is_empty() {
                None
            } else {
                let dialect = sql_snippets::SqlDialect::from_service_kind(self.profile.kind);
                sql_execution::resolve_execution_target(
                    &full_sql,
                    selection,
                    self.execution_mode,
                    dialect,
                )
                .filter(|target| !target.range.is_empty())
                .map(|target| (target.range, cx.theme().success))
            }
        };
        if next == self.last_execution_frame {
            return;
        }
        self.last_execution_frame = next.clone();
        let (decorations, gutter_decorations) = match next {
            Some((range, color)) => (
                vec![
                    RangeDecoration::new(range.clone())
                        .with_style(RangeDecorationStyle::Fill)
                        .with_color(color.opacity(0.08)),
                    RangeDecoration::new(range.clone())
                        .with_style(RangeDecorationStyle::Frame)
                        .with_color(color.opacity(0.65)),
                ],
                vec![GutterDecoration::new(range).with_color(color.opacity(0.90))],
            ),
            None => (Vec::new(), Vec::new()),
        };
        self.execution_frame.set(decorations, cx);
        self.execution_gutter.set(gutter_decorations, cx);
    }

    /// Switches how `Ctrl+Enter` resolves SQL and refreshes the execution frame.
    fn set_execution_mode(&mut self, mode: QueryExecutionMode, cx: &mut Context<Self>) {
        self.execution_mode = mode;
        self.sync_execution_frame(cx);
        cx.notify();
    }

    fn run_pending_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session_status(cx) != ConnectionStatus::Ready || self.table.is_submitting(cx) {
            return;
        }
        let Some(sql) = self.pending_query.take() else {
            return;
        };
        self.editor
            .update(cx, |editor, cx| editor.set_value(sql.clone(), window, cx));
        cx.emit(SqlPanelEvent::SessionChanged);
        self.execute_query_text(sql, window, cx);
    }

    fn run_pending_proposed_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session_status(cx) != ConnectionStatus::Ready
            || self.running.is_some()
            || self.table.is_submitting(cx)
            || window.has_active_dialog(cx)
        {
            return;
        }
        let Some(sql) = self.pending_proposed_query.take() else {
            return;
        };
        self.run_guarded_sql(sql, window, cx);
    }

    fn subscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.clone();
        let editor_subscription = cx.subscribe_in(
            &editor,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter {
                    secondary: true, ..
                } => this.run_query(window, cx),
                InputEvent::Change => {
                    cx.emit(SqlPanelEvent::SessionChanged);
                    this.ensure_referenced_table_columns(cx);
                    this.sync_execution_frame(cx);
                }
                InputEvent::PressEnter { .. } | InputEvent::Focus | InputEvent::Blur => {}
            },
        );
        self._subscriptions.push(editor_subscription);

        let edits_subscription = cx.subscribe(&editor, |this, _, event: &InputEditsEvent, cx| {
            this.rewind_snippet_caret(event, cx);
        });
        self._subscriptions.push(edits_subscription);

        // Caret moves and selection changes notify the editor without emitting an input event.
        let frame_observer = cx.observe(&editor, |this, _, cx| {
            this.sync_execution_frame(cx);
        });
        self._subscriptions.push(frame_observer);

        let ai_prompt = self.ai_prompt.clone();
        let ai_prompt_subscription = cx.subscribe(&ai_prompt, |this, _, event: &InputEvent, cx| {
            if matches!(
                event,
                InputEvent::PressEnter {
                    secondary: false,
                    ..
                }
            ) && this.ai_bar_open
                && this.ai_running.is_none()
            {
                this.start_ai(SqlAssistMode::Generate, cx);
            }
        });
        self._subscriptions.push(ai_prompt_subscription);

        // The manager owns the session; a `Ready` transition releases whatever statement was
        // queued while it was connecting and loads the active database's tables. Catalog
        // invalidations reload those tables once the session is ready; `ensure_active_tables`
        // never reconnects, so a disconnect or a failed load cannot loop.
        let connections = self.connections.clone();
        let connection_subscription = cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ConnectionEvent, window, cx| match event {
                ConnectionEvent::StateChanged(id) => {
                    if *id != this.profile.id {
                        return;
                    }
                    this.prune_stale_sessions(cx);
                    match this.session_status(cx) {
                        ConnectionStatus::Ready => {
                            this.ensure_active_tables(cx);
                            this.run_pending_query(window, cx);
                            this.run_pending_proposed_query(window, cx);
                        }
                        ConnectionStatus::Connecting => {
                            this.banner_seq = this.banner_seq.wrapping_add(1);
                        }
                        ConnectionStatus::Failed(_) => {
                            // The queued statement belongs to the attempt that failed; running it on
                            // a much later reconnect would be a surprise.
                            this.pending_query = None;
                            this.pending_proposed_query = None;
                            this.banner_seq = this.banner_seq.wrapping_add(1);
                        }
                        ConnectionStatus::Idle => {}
                    }
                    cx.notify();
                }
                ConnectionEvent::CatalogChanged(id, scope) => {
                    if *id != this.profile.id {
                        return;
                    }
                    let active = this.active_database.clone().or_else(|| {
                        this.connections
                            .read(cx)
                            .primary_database(this.profile.id)
                            .map(str::to_string)
                    });
                    let relevant = match scope {
                        CatalogScope::All | CatalogScope::Databases => true,
                        CatalogScope::Tables { database, .. } => {
                            database.as_deref() == active.as_deref()
                        }
                        _ => false,
                    };
                    if matches!(scope, CatalogScope::All | CatalogScope::Tables { .. }) {
                        this.clear_fk_cache();
                        this.ensure_result_fk_metadata(cx);
                    }
                    if relevant {
                        this.ensure_active_tables(cx);
                        this.ensure_referenced_table_columns(cx);
                        cx.notify();
                    }
                }
                ConnectionEvent::HostKeyUnknown { .. } => {}
            },
        );
        self._subscriptions.push(connection_subscription);

        self._subscriptions
            .extend(Self::table_subscriptions(&self.table, window, cx));
    }

    /// Builds the observers that keep a result table redrawing and route double-click editing.
    fn table_subscriptions(
        table: &ResultTable,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        let table_state = table.state().clone();
        let table_observer = cx.observe(&table_state, |_, _, cx| {
            cx.notify();
        });
        let table_events = cx.subscribe_in(
            &table_state,
            window,
            |this, _, event: &TableEvent, window, cx| {
                if let TableEvent::DoubleClickedCell(row_ix, col_ix) = event
                    && let Some(data_col) = col_ix.checked_sub(1)
                {
                    this.begin_cell_edit(*row_ix, data_col, window, cx);
                }
            },
        );
        vec![table_observer, table_events]
    }

    /// Makes the result tab `id` the active grid and syncs `table`/`last_result` to it.
    fn select_result_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(index) = self.result_tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        if self.active_result_tab_id != Some(id) {
            self.result_generation = self.result_generation.wrapping_add(1);
        }
        let table = self.result_tabs[index].view.table.clone();
        let result = self.result_tabs[index].view.result.clone();
        let database = self.result_tabs[index].view.database.clone();
        self.active_result_tab_id = Some(id);
        self.table = table;
        self.last_result = Some(result);
        self.result_database = database;
        self.ensure_result_fk_metadata(cx);
    }

    /// Switches the bottom pane to the result tab `id`.
    fn activate_result_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        self.select_result_tab(id, cx);
        self.result_tab = ResultTab::Results;
        cx.notify();
    }

    /// Closes result tab `id`, selecting its nearest neighbour when it was active.
    fn close_result_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(index) = self.result_tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let was_active = self.active_result_tab_id == Some(id);
        self.result_tabs.remove(index);
        if was_active {
            if self.result_tabs.is_empty() {
                self.result_generation = self.result_generation.wrapping_add(1);
                self.active_result_tab_id = None;
                self.last_result = None;
                self.result_database = None;
                self.table = self.empty_table.clone();
                self.reset_empty_table(cx);
            } else {
                let next_index = index.min(self.result_tabs.len() - 1);
                let next_id = self.result_tabs[next_index].id;
                self.select_result_tab(next_id, cx);
            }
        }
        cx.notify();
    }

    /// Restores the empty placeholder grid used when no result tabs remain.
    fn reset_empty_table(&self, cx: &mut Context<Self>) {
        self.empty_table
            .set_result(Arc::new(TabularResult::empty()), cx);
        self.empty_table.set_read_only(self.is_read_only(), cx);
        self.empty_table.set_submitting(false, cx);
        self.empty_table.set_query_running(false, cx);
    }

    /// Drops the oldest droppable result tab until the cap is met. Unpinned clean tabs are
    /// preferred, then any clean tab, and finally pinned or edited tabs only when unavoidable.
    fn enforce_result_tab_cap(&mut self, cx: &mut Context<Self>) {
        while self.result_tabs.len() > MAX_RESULT_TABS {
            let active_id = self.active_result_tab_id;
            let drop_index =
                self.result_tabs
                    .iter()
                    .enumerate()
                    .find(|(_, tab)| {
                        Some(tab.id) != active_id && !tab.pinned && !tab.has_pending_edits(cx)
                    })
                    .or_else(|| {
                        self.result_tabs.iter().enumerate().find(|(_, tab)| {
                            Some(tab.id) != active_id && !tab.has_pending_edits(cx)
                        })
                    })
                    .or_else(|| {
                        self.result_tabs
                            .iter()
                            .enumerate()
                            .find(|(_, tab)| Some(tab.id) != active_id && !tab.pinned)
                    })
                    .or_else(|| {
                        self.result_tabs
                            .iter()
                            .enumerate()
                            .find(|(_, tab)| Some(tab.id) != active_id)
                    })
                    .map(|(index, _)| index);
            let Some(drop_index) = drop_index else {
                break;
            };
            self.result_tabs.remove(drop_index);
        }
    }

    /// Records a finished SQL statement in the console output log, capped at the newest entries.
    fn record_output(&mut self, database: Option<String>, sql: String, status: OutputLogStatus) {
        let id = self.next_output_id;
        self.next_output_id = self.next_output_id.wrapping_add(1);
        if self.output_log.len() >= MAX_OUTPUT_LOG_ENTRIES {
            self.output_log.remove(0);
        }
        self.output_log.push(OutputLogEntry {
            id,
            timestamp: output_timestamp(),
            database,
            sql,
            status,
        });
    }

    /// Writes an updated result back into the active tab and mirrors it in `last_result`.
    fn update_active_result(&mut self, result: Arc<TabularResult>) {
        if let Some(active_id) = self.active_result_tab_id
            && let Some(tab) = self.result_tabs.iter_mut().find(|tab| tab.id == active_id)
        {
            tab.view.rows = result.row_count();
            tab.view.result = result.clone();
        }
        self.last_result = Some(result);
    }

    fn clear_fk_cache(&mut self) {
        self.fk_cache.clear();
        self.fk_in_flight.clear();
        self.fk_epoch = self.fk_epoch.wrapping_add(1);
    }

    fn make_fk_handler(&self, tab_id: u64, cx: &mut Context<Self>) -> FkHandler {
        let panel = cx.entity().downgrade();
        Rc::new(move |action, row_ix, link_ix, window, cx| {
            let _ = panel.update(cx, |this, cx| {
                this.handle_fk_action(tab_id, action, row_ix, link_ix, window, cx);
            });
        })
    }

    /// Resolves or reuses background FK metadata for the active result view.
    fn ensure_result_fk_metadata(&mut self, cx: &mut Context<Self>) {
        let Some(tab_id) = self.active_result_tab_id else {
            return;
        };
        let Some(index) = self.result_tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        let dialect = self.dialect();
        let Some(key) = view_fk_target_key(&self.result_tabs[index].view, dialect) else {
            return;
        };
        let table = self.result_tabs[index].view.table.clone();
        if let Some(details) = self.fk_cache.get(&key).cloned() {
            let links = fk_links_from_details(&self.result_tabs[index].view, &details);
            let handler = self.make_fk_handler(tab_id, cx);
            table.set_fk_links(links, Some(handler), cx);
            return;
        }
        if self.fk_in_flight.contains(&key) {
            return;
        }
        let database = key.0.clone();
        let request_name = key.1.clone();
        let Some(sql_provider) = self
            .connections
            .read(cx)
            .sql_for_database(self.profile.id, database.as_deref())
        else {
            return;
        };
        self.fk_in_flight.insert(key.clone());
        let epoch = self.fk_epoch;
        let describe = runtime::spawn_io(cx, async move {
            sql_provider.describe_object(&request_name).await
        });
        cx.spawn(async move |this, cx| {
            let outcome = describe.await;
            let _ = this.update(cx, |this, cx| {
                if this.fk_epoch != epoch {
                    return;
                }
                this.fk_in_flight.remove(&key);
                if let Ok(details) = outcome {
                    let details = Arc::new(details);
                    this.fk_cache.insert(key.clone(), details);
                    this.apply_cached_fk_for_key(&key, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Applies cached FK metadata to the active view when it resolves to `key`.
    fn apply_cached_fk_for_key(&mut self, key: &(Option<String>, String), cx: &mut Context<Self>) {
        let Some(tab_id) = self.active_result_tab_id else {
            return;
        };
        let Some(index) = self.result_tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        let dialect = self.dialect();
        if view_fk_target_key(&self.result_tabs[index].view, dialect).as_ref() != Some(key) {
            return;
        }
        let Some(details) = self.fk_cache.get(key).cloned() else {
            return;
        };
        let view = &self.result_tabs[index].view;
        let table = view.table.clone();
        let links = fk_links_from_details(view, &details);
        let handler = self.make_fk_handler(tab_id, cx);
        table.set_fk_links(links, Some(handler), cx);
    }

    fn apply_result_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab_id) = self.active_result_tab_id {
            self.apply_filter_for_tab(tab_id, window, cx);
        }
    }

    fn apply_filter_for_tab(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            return;
        }
        let Some((typed, applied, has_source, base_sql)) = self
            .result_tabs
            .iter()
            .find(|tab| tab.id == tab_id)
            .map(|tab| {
                (
                    tab.view.filter_input.read(cx).value().to_string(),
                    tab.view.filter.clone(),
                    tab.view.source.is_some(),
                    tab.view.base_sql.clone(),
                )
            })
        else {
            return;
        };
        if !has_source {
            return;
        }
        let filter = typed.trim().to_string();
        if filter == applied {
            return;
        }
        self.navigate_result(tab_id, base_sql, filter, None, false, window, cx);
    }

    fn clear_result_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.active_result_tab_id.and_then(|tab_id| {
            self.result_tabs
                .iter()
                .find(|tab| tab.id == tab_id)
                .map(|tab| tab.view.filter_input.clone())
        }) else {
            return;
        };
        input.update(cx, |input, cx| input.set_value("", window, cx));
        self.apply_result_filter(window, cx);
    }

    /// Executes `base_sql` (optionally filtered) against the tab's original database and installs
    /// the result as a new history entry on `tab_id`.
    ///
    /// `referenced` is the table a followed foreign key points to.
    #[allow(clippy::too_many_arguments)]
    fn navigate_result(
        &mut self,
        tab_id: u64,
        base_sql: String,
        filter: String,
        referenced: Option<TableRef>,
        discard_forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            return;
        }
        self.table.commit_active_editor(window, cx);
        let filter = filter.trim().to_string();
        let sql_to_run = if filter.is_empty() {
            base_sql.clone()
        } else {
            match compose_filter(&base_sql, &filter, self.dialect()) {
                Ok(sql) => sql,
                Err(err) => {
                    self.report_message(
                        StatusMessage::error(format!("Filter rejected: {err}")),
                        cx,
                    );
                    return;
                }
            }
        };
        let Some(index) = self.result_tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        if !discard_forward {
            let forward_pending: usize = self.result_tabs[index]
                .forward
                .iter()
                .map(|view| view.table.pending_edit_count(cx))
                .sum();
            if forward_pending > 0 {
                self.confirm_discard_forward_edits(
                    tab_id,
                    base_sql,
                    filter,
                    referenced,
                    forward_pending,
                    window,
                    cx,
                );
                return;
            }
        }
        if self.result_tabs[index].back.len() >= MAX_RESULT_HISTORY {
            let has_clean = self.result_tabs[index]
                .back
                .iter()
                .any(|view| view.table.pending_edit_count(cx) == 0);
            if !has_clean {
                self.report_message(
                    StatusMessage::error(
                        "Cannot navigate: result history is full of pending edits",
                    ),
                    cx,
                );
                return;
            }
        }
        let database = self.result_tabs[index].view.database.clone();
        let Some(provider) = self.execution_provider(database.as_deref(), cx) else {
            self.status = RunStatus::Error("Not connected".to_string());
            self.error_seq = self.error_seq.wrapping_add(1);
            cx.notify();
            return;
        };

        let token = CancellationToken::new();
        let request_token = token.clone();
        let request = QueryRequest {
            max_rows: self.row_limit,
            ..QueryRequest::new(sql_to_run.clone())
                .with_timeout(QUERY_TIMEOUT)
                .with_cancel(request_token)
                .with_read_only(self.read_only_session)
                .with_resolve_edit_target(!self.is_read_only())
        };
        // A read-only session cannot hold a temporary table.
        let checked_table =
            referenced.filter(|_| self.dialect() == Dialect::MySql && !self.is_read_only());
        let check = checked_table.map(|table| {
            let schema = table.schema.as_deref().unwrap_or("");
            let name = quote_object_parts(schema, &table.name, Dialect::MySql);
            let sql = format!("SHOW CREATE TABLE {name}");
            let request = QueryRequest::new(sql.clone())
                .with_max_rows(1)
                .with_timeout(QUERY_TIMEOUT)
                .with_cancel(token.clone());
            let session = provider.clone();
            let check = runtime::spawn_io(cx, async move {
                ensure_regular_table(&session.execute(request).await?, &name)
            });
            (sql, check)
        });
        let started = Instant::now();
        self.nav_generation = self.nav_generation.wrapping_add(1);
        let nav_generation = self.nav_generation;
        self.status = RunStatus::Running { started };
        self.table.set_query_running(true, cx);
        if self.notice.take().is_some() {
            self.notice_seq = self.notice_seq.wrapping_add(1);
        }
        self.start_timer(cx);
        let running_table = self.table.clone();
        let first_sql = check.as_ref().map_or(&sql_to_run, |(sql, _)| sql).clone();
        self.running_sql = Some((first_sql, database.clone()));
        let handle = cx.spawn_in(window, async move |this, cx| {
            let checked = match check {
                Some((sql, check)) => check.await.map_err(|err| (sql, err)),
                None => Ok(()),
            };
            let (executed_sql, outcome) = match checked {
                Ok(()) => {
                    let query = this.update(cx, |this, cx| {
                        this.running_sql = Some((sql_to_run.clone(), database.clone()));
                        runtime::spawn_io(cx, async move { provider.execute(request).await })
                    });
                    let Ok(query) = query else { return };
                    (sql_to_run, query.await)
                }
                Err((sql, err)) => (sql, Err(err)),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.nav_generation != nav_generation {
                    return;
                }
                this.running = None;
                this.timer = None;
                this.running_sql = None;
                running_table.set_query_running(false, cx);
                this.finish_navigation(
                    tab_id,
                    base_sql,
                    filter,
                    executed_sql,
                    database,
                    outcome,
                    started,
                    window,
                    cx,
                );
                cx.notify();
            });
        });
        self.running = Some((token, handle));
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn confirm_discard_forward_edits(
        &mut self,
        tab_id: u64,
        base_sql: String,
        filter: String,
        referenced: Option<TableRef>,
        pending: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _window, _cx| {
            let panel = panel.clone();
            let base_sql = base_sql.clone();
            let filter = filter.clone();
            let referenced = referenced.clone();
            dialog
                .title(format!("Discard {pending} unsaved edits?"))
                .w(px(460.))
                .child(
                    div().text_sm().child(
                        "Navigating will discard pending cell edits in the forward history.",
                    ),
                )
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().trigger(|button| button.label("Cancel")))
                        .child(
                            Button::new("sql-discard-forward-edits")
                                .danger()
                                .label("Discard & Go")
                                .on_click(move |_, window, cx| {
                                    let base_sql = base_sql.clone();
                                    let filter = filter.clone();
                                    let referenced = referenced.clone();
                                    let _ = panel.update(cx, |this, cx| {
                                        this.navigate_result(
                                            tab_id, base_sql, filter, referenced, true, window, cx,
                                        );
                                    });
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_navigation(
        &mut self,
        tab_id: u64,
        base_sql: String,
        filter: String,
        sql: String,
        database: Option<String>,
        outcome: CoreResult<TabularResult>,
        started: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let Some(index) = self.result_tabs.iter().position(|tab| tab.id == tab_id) else {
            match &outcome {
                Ok(result) => self.record_output(
                    database,
                    sql,
                    OutputLogStatus::Success {
                        rows: result.row_count(),
                        rows_affected: result.rows_affected,
                        has_columns: !result.columns.is_empty(),
                        duration_ms: elapsed_ms,
                    },
                ),
                Err(CoreError::Cancelled) => {
                    self.record_output(database, sql, OutputLogStatus::Cancelled)
                }
                Err(err) => {
                    self.record_output(database, sql, OutputLogStatus::Error(err.to_string()))
                }
            }
            self.status = self
                .active_result_tab_id
                .and_then(|active| self.result_tabs.iter().find(|tab| tab.id == active))
                .map(|tab| RunStatus::Done {
                    elapsed_ms: tab.view.duration_ms,
                    rows: tab.view.rows,
                    truncated: tab.view.result.truncated,
                    rows_affected: tab.view.result.rows_affected,
                })
                .unwrap_or(RunStatus::Idle);
            return;
        };
        match outcome {
            Ok(result) => {
                self.record_output(
                    database.clone(),
                    sql.clone(),
                    OutputLogStatus::Success {
                        rows: result.row_count(),
                        rows_affected: result.rows_affected,
                        has_columns: !result.columns.is_empty(),
                        duration_ms: elapsed_ms,
                    },
                );
                let result = Arc::new(result);
                let (old_filter, old_filter_input) = {
                    let tab = &self.result_tabs[index];
                    (tab.view.filter.clone(), tab.view.filter_input.clone())
                };
                old_filter_input.update(cx, |input, cx| {
                    input.set_value(old_filter, window, cx);
                });
                let new_view = self.make_result_view(
                    base_sql, filter, sql, result, elapsed_ms, database, tab_id, window, cx,
                );
                let new_title = new_view.title.clone();
                {
                    let tab = &mut self.result_tabs[index];
                    let old_view = std::mem::replace(&mut tab.view, new_view);
                    tab.title = new_title;
                    if tab.back.len() >= MAX_RESULT_HISTORY
                        && let Some(position) = tab
                            .back
                            .iter()
                            .position(|view| view.table.pending_edit_count(cx) == 0)
                    {
                        tab.back.remove(position);
                    }
                    for view in &tab.forward {
                        view.table.reset_editing_state(cx);
                    }
                    tab.forward.clear();
                    tab.back.push(old_view);
                }
                self.active_result_tab_id = Some(tab_id);
                self.result_generation = self.result_generation.wrapping_add(1);
                let (table, result, result_database, rows, duration_ms, truncated, rows_affected) = {
                    let view = &self.result_tabs[index].view;
                    (
                        view.table.clone(),
                        view.result.clone(),
                        view.database.clone(),
                        view.rows,
                        view.duration_ms,
                        view.result.truncated,
                        view.result.rows_affected,
                    )
                };
                self.table = table;
                self.last_result = Some(result);
                self.result_database = result_database;
                self.result_tab = ResultTab::Results;
                self.result_seq = self.result_seq.wrapping_add(1);
                self.status = RunStatus::Done {
                    elapsed_ms: duration_ms,
                    rows,
                    truncated,
                    rows_affected,
                };
                if self.notice.take().is_some() {
                    self.notice_seq = self.notice_seq.wrapping_add(1);
                }
                self.profiles
                    .update(cx, |model, cx| model.clear_error_status(cx));
                self.ensure_result_fk_metadata(cx);
            }
            Err(CoreError::Cancelled) => {
                self.record_output(database, sql, OutputLogStatus::Cancelled);
                if matches!(self.status, RunStatus::Running { .. }) {
                    self.status = RunStatus::Cancelled;
                }
            }
            Err(err) => {
                let message = err.to_string();
                self.record_output(database, sql, OutputLogStatus::Error(message.clone()));
                self.status = RunStatus::Error(message);
                self.error_seq = self.error_seq.wrapping_add(1);
            }
        }
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate_history(true, window, cx);
    }

    fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate_history(false, window, cx);
    }

    fn navigate_history(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            return;
        }
        self.table.commit_active_editor(window, cx);
        let Some(tab_id) = self.active_result_tab_id else {
            return;
        };
        let Some(index) = self.result_tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        let current_input = self.result_tabs[index].view.filter_input.clone();
        let current_filter = self.result_tabs[index].view.filter.clone();
        if back && self.result_tabs[index].back.is_empty() {
            return;
        }
        if !back && self.result_tabs[index].forward.is_empty() {
            return;
        }
        current_input.update(cx, |input, cx| {
            input.set_value(current_filter, window, cx);
        });

        let (table, result, database, duration_ms, rows, restored_input, restored_filter) = {
            let tab = &mut self.result_tabs[index];
            let restored = if back {
                tab.back.pop()
            } else {
                tab.forward.pop()
            };
            let Some(restored) = restored else {
                return;
            };
            let old = std::mem::replace(&mut tab.view, restored);
            if back {
                tab.forward.push(old);
            } else {
                tab.back.push(old);
            }
            tab.title = tab.view.title.clone();
            let view = &tab.view;
            (
                view.table.clone(),
                view.result.clone(),
                view.database.clone(),
                view.duration_ms,
                view.rows,
                view.filter_input.clone(),
                view.filter.clone(),
            )
        };
        restored_input.update(cx, |input, cx| {
            input.set_value(restored_filter, window, cx);
        });

        self.active_result_tab_id = Some(tab_id);
        self.result_generation = self.result_generation.wrapping_add(1);
        self.table = table;
        self.last_result = Some(result.clone());
        self.result_database = database;
        self.result_tab = ResultTab::Results;
        self.status = RunStatus::Done {
            elapsed_ms: duration_ms,
            rows,
            truncated: result.truncated,
            rows_affected: result.rows_affected,
        };
        self.ensure_result_fk_metadata(cx);
        self.table.focus(window, cx);
        cx.notify();
    }

    fn on_result_navigate_back(
        &mut self,
        _: &ResultNavigateBack,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.go_back(window, cx);
    }

    fn on_result_navigate_forward(
        &mut self,
        _: &ResultNavigateForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.go_forward(window, cx);
    }

    fn on_preview_foreign_key_row(
        &mut self,
        _: &PreviewForeignKeyRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            self.show_local_notice("Wait for the running query to finish", cx);
            return;
        }
        let Some((row_ix, data_col)) = self.table.selected_data_cell(cx) else {
            self.show_local_notice(
                "Select a foreign key cell to preview its referenced row",
                cx,
            );
            return;
        };
        let links = self.table.fk_links(cx);
        let Some((link_ix, _)) = links.iter().enumerate().find(|(_, link)| {
            link.pairs
                .iter()
                .any(|pair| pair.data_col == Some(data_col))
        }) else {
            self.show_local_notice("Selected cell is not a foreign key", cx);
            return;
        };
        let Some(tab_id) = self.active_result_tab_id else {
            return;
        };
        self.handle_fk_action(tab_id, FkAction::Preview, row_ix, link_ix, window, cx);
    }

    fn handle_fk_action(
        &mut self,
        tab_id: u64,
        action: FkAction,
        row_ix: usize,
        link_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            self.show_local_notice("Wait for the running query to finish", cx);
            return;
        }
        type ResolvedFkRow = (Option<String>, FkLink, Vec<(String, String, CellValue)>);
        let resolved: Result<ResolvedFkRow, String> = {
            let Some(tab) = self.result_tabs.iter().find(|tab| tab.id == tab_id) else {
                return;
            };
            (|| {
                let links = tab.view.table.fk_links(cx);
                let link = links
                    .get(link_ix)
                    .cloned()
                    .ok_or_else(|| "foreign key link is no longer available".to_string())?;
                let mut values = Vec::with_capacity(link.pairs.len());
                for pair in &link.pairs {
                    let data_col = pair
                        .data_col
                        .ok_or_else(|| "key column is missing from the result".to_string())?;
                    let value = tab
                        .view
                        .table
                        .state()
                        .read(cx)
                        .delegate()
                        .cell_value(row_ix, data_col)
                        .ok_or_else(|| "row is no longer available".to_string())?;
                    if matches!(value, CellValue::Null) {
                        return Err("key value is NULL".to_string());
                    }
                    values.push((pair.ref_col.clone(), pair.sql_type.clone(), value));
                }
                Ok((tab.view.database.clone(), link, values))
            })()
        };
        let (database, link, key_values) = match resolved {
            Ok(resolved) => resolved,
            Err(err) => {
                self.report_message(
                    StatusMessage::error(format!("Cannot open foreign key row: {err}")),
                    cx,
                );
                return;
            }
        };
        let refs: Vec<(&str, &str, &CellValue)> = key_values
            .iter()
            .map(|(column, sql_type, value)| (column.as_str(), sql_type.as_str(), value))
            .collect();
        let dialect = self.dialect();
        let predicate = match key_predicate(&refs, dialect) {
            Ok(predicate) => predicate,
            Err(err) => {
                self.report_message(
                    StatusMessage::error(format!("Cannot open foreign key row: {err}")),
                    cx,
                );
                return;
            }
        };
        let base_sql = select_preview_dialect(&link.ref_table, PREVIEW_ROWS, dialect);
        match action {
            FkAction::GoTo => {
                let referenced = Some(link.ref_table);
                self.navigate_result(tab_id, base_sql, predicate, referenced, false, window, cx);
            }
            FkAction::Preview => {
                let sql = match compose_filter(&base_sql, &predicate, dialect) {
                    Ok(sql) => sql,
                    Err(err) => {
                        self.report_message(
                            StatusMessage::error(format!("Cannot preview row: {err}")),
                            cx,
                        );
                        return;
                    }
                };
                self.open_fk_preview(tab_id, &link, database, sql, row_ix, link_ix, window, cx);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_fk_preview(
        &mut self,
        tab_id: u64,
        link: &FkLink,
        database: Option<String>,
        sql: String,
        row_ix: usize,
        link_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            self.show_local_notice("Wait for the running query to finish", cx);
            return;
        }
        let Some(sql_provider) = self
            .connections
            .read(cx)
            .sql_for_database(self.profile.id, database.as_deref())
        else {
            self.report_message(
                StatusMessage::error("Not connected — cannot preview row"),
                cx,
            );
            return;
        };
        let qualified = match link.ref_table.schema.as_deref().map(str::trim) {
            Some(schema) if !schema.is_empty() => {
                format!("{schema}.{}", link.ref_table.name)
            }
            _ => link.ref_table.name.clone(),
        };
        let title = format!("Row in {qualified}");
        let cancel = CancellationToken::new();
        let request_token = cancel.clone();
        let panel = cx.entity().downgrade();
        let on_go_to = move |window: &mut Window, cx: &mut App| {
            let _ = panel.update(cx, |this, cx| {
                this.handle_fk_action(tab_id, FkAction::GoTo, row_ix, link_ix, window, cx);
            });
        };
        let view = open_row_preview_dialog(title, cancel.clone(), on_go_to, window, cx);
        let view = view.downgrade();
        let request = QueryRequest {
            max_rows: Some(1),
            ..QueryRequest::new(sql)
                .with_timeout(QUERY_TIMEOUT)
                .with_cancel(request_token)
                .with_read_only(self.read_only_session)
                .with_resolve_edit_target(false)
        };
        let query = runtime::spawn_io(cx, async move { sql_provider.execute(request).await });
        cx.spawn(async move |this, cx| {
            let outcome = query.await;
            let _ = this.update(cx, |_, cx| {
                if cancel.is_cancelled() {
                    return;
                }
                let _ = view.update(cx, |view, cx| match outcome {
                    Ok(result) => {
                        if result.rows.is_empty() {
                            view.set_state(RowPreviewState::Empty, cx);
                        } else {
                            view.set_state(RowPreviewState::Ready(Arc::new(result)), cx);
                        }
                    }
                    Err(CoreError::Cancelled) => {}
                    Err(err) => view.set_state(RowPreviewState::Error(err.to_string()), cx),
                });
            });
        })
        .detach();
    }

    fn start_timer(&mut self, cx: &mut Context<Self>) {
        self.timer = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TIMER_TICK).await;
                let running = this
                    .update(cx, |this, cx| {
                        if matches!(this.status, RunStatus::Running { .. }) {
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !running {
                    break;
                }
            }
        }));
    }

    fn stop_query(&mut self) {
        self.nav_generation = self.nav_generation.wrapping_add(1);
        if let Some((token, task)) = self.running.take() {
            token.cancel();
            drop(task);
        }
        self.timer = None;
        self.running_sql = None;
    }

    fn stop_ai(&mut self) {
        if let Some((token, task)) = self.ai_running.take() {
            token.cancel();
            drop(task);
        }
    }

    fn set_all_tables_query_running(&self, running: bool, cx: &mut App) {
        self.table.set_query_running(running, cx);
        self.empty_table.set_query_running(running, cx);
        for tab in &self.result_tabs {
            tab.view.table.set_query_running(running, cx);
            for view in &tab.back {
                view.table.set_query_running(running, cx);
            }
            for view in &tab.forward {
                view.table.set_query_running(running, cx);
            }
        }
    }

    fn cancel_query(&mut self, cx: &mut Context<Self>) {
        let had_running = self.running.is_some();
        let running_sql = self.running_sql.take();
        self.stop_query();
        if !had_running {
            return;
        }
        if let Some((sql, database)) = running_sql {
            self.record_output(database, sql, OutputLogStatus::Cancelled);
        }
        self.set_all_tables_query_running(false, cx);
        self.status = RunStatus::Cancelled;
        cx.notify();
    }

    /// Handles `Escape`: cancel a running query first, otherwise close the Info tab.
    fn on_cancel_query(&mut self, _: &CancelQuery, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            self.cancel_query(cx);
            return;
        }
        if self.result_tab == ResultTab::Info && self.info_view.is_some() {
            self.close_info_tab(window, cx);
        }
    }

    /// Resolves the SQL target at the caret (or selection) using the current execution mode.
    fn resolve_target(&self, cx: &App) -> Option<sql_execution::ExecutionTarget> {
        let editor = self.editor.read(cx);
        let full_sql = editor.value().to_string();
        let selection = editor.selected_range();
        let dialect = sql_snippets::SqlDialect::from_service_kind(self.profile.kind);
        sql_execution::resolve_execution_target(&full_sql, selection, self.execution_mode, dialect)
    }

    /// Runs the SQL at the caret (or the selection) using the current execution mode.
    ///
    /// Triggered by `Ctrl+Enter` and the toolbar play button. The editor buffer is never modified.
    fn run_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(SqlPanelEvent::ResultsRequested);
        if self.running.is_some() || self.table.is_submitting(cx) || window.has_active_dialog(cx) {
            return;
        }
        self.table.commit_active_editor(window, cx);
        let Some(target) = self.resolve_target(cx) else {
            return;
        };
        self.run_guarded_sql(target.sql, window, cx);
    }

    /// Opens the production write confirmation for `sql` without executing it yet.
    fn open_prod_query_confirmation(
        &mut self,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = ProdQueryTarget {
            sql,
            endpoint: self.endpoint_identity(),
            active_database: self.active_database.clone(),
            profile_name: self.profile.name.clone(),
            environment: self.profile.environment,
        };
        let dialect = self.dialect();
        let database = self
            .active_database
            .clone()
            .or_else(|| self.profile.database.clone())
            .unwrap_or_else(|| "default".to_string());
        let connection_name = target.profile_name.clone();
        let sql = target.sql.clone();
        let panel = cx.entity().downgrade();
        crate::dialogs::open_prod_query_confirm_dialog(
            sql,
            dialect,
            connection_name,
            database,
            move |window, cx| {
                let target = target.clone();
                let _ = panel.update(cx, |this, cx| {
                    this.confirm_prod_query(target, window, cx);
                });
            },
            window,
            cx,
        );
        cx.notify();
    }

    /// Re-validates everything the production write confirmation covered before executing.
    fn confirm_prod_query(
        &mut self,
        target: ProdQueryTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            self.report_message(
                StatusMessage::error(
                    "A query or submit is already in progress — production query cancelled",
                ),
                cx,
            );
            return;
        }
        if self.is_read_only() {
            self.report_message(
                StatusMessage::error("Connection is read-only — cannot execute a production write"),
                cx,
            );
            return;
        }
        if self.endpoint_identity() != target.endpoint {
            self.report_message(
                StatusMessage::error("Connection changed — production query cancelled"),
                cx,
            );
            return;
        }
        if self.active_database != target.active_database {
            self.report_message(
                StatusMessage::error("Active database changed — production query cancelled"),
                cx,
            );
            return;
        }
        if self.profile.name != target.profile_name
            || self.profile.environment != target.environment
        {
            self.report_message(
                StatusMessage::error("Connection changed — production query cancelled"),
                cx,
            );
            return;
        }
        let pending = self.table.pending_edit_count(cx);
        if pending > 0 {
            self.confirm_discard_edits(target.sql, false, pending, window, cx);
            return;
        }
        self.execute_query_text(target.sql, window, cx);
    }

    /// Starts an Explain request for the SQL at the caret.
    ///
    /// Actual plans on write statements always require a confirmation because the statement
    /// executes before its transaction is rolled back.
    fn request_explain(&mut self, mode: ExplainMode, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            return;
        }
        let Some(target) = self.resolve_target(cx) else {
            return;
        };
        if self
            .connections
            .read(cx)
            .sql_for_database(self.profile.id, self.active_database.as_deref())
            .is_none()
        {
            self.status = RunStatus::Error("Not connected".to_string());
            self.error_seq = self.error_seq.wrapping_add(1);
            cx.notify();
            cx.emit(SqlPanelEvent::SessionChanged);
            return;
        }
        let dialect = self.dialect();
        if mode == ExplainMode::Actual && !kestrel_core::is_read_only_dialect(&target.sql, dialect)
        {
            self.open_explain_confirmation(target.sql, mode, window, cx);
            return;
        }
        self.execute_explain(target.sql, mode, window, cx);
    }

    fn open_explain_confirmation(
        &mut self,
        sql: String,
        mode: ExplainMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let danger = self.writable_prod();
        let prod_confirmed = danger;
        let dialog_endpoint = self.endpoint_identity();
        let dialog_database = self.active_database.clone();
        let panel = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _window, cx| {
            let panel = panel.clone();
            let sql = sql.clone();
            let dialog_endpoint = dialog_endpoint.clone();
            let dialog_database = dialog_database.clone();
            let theme = cx.theme().clone();
            let confirm_button = Button::new("sql-explain-confirm")
                .debug_selector(|| "sql-explain-confirm".to_string())
                .label("Explain Analyze")
                .on_click(move |_, window, cx| {
                    let panel = panel.clone();
                    let sql = sql.clone();
                    let dialog_endpoint = dialog_endpoint.clone();
                    let dialog_database = dialog_database.clone();
                    window.close_dialog(cx);
                    let _ = panel.update(cx, |this, cx| {
                        this.confirm_explain_actual(
                            sql,
                            mode,
                            prod_confirmed,
                            dialog_endpoint,
                            dialog_database,
                            window,
                            cx,
                        );
                    });
                });
            let confirm_button = if danger {
                confirm_button.danger()
            } else {
                confirm_button.primary()
            };
            let body = v_flex()
                .id("sql-explain-dialog")
                .debug_selector(|| "sql-explain-dialog".to_string())
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .child("This statement will execute and then be rolled back. Locks are taken, triggers fire, and sequences or identity values still advance."),
                );
            let body = if danger {
                body.child(
                    div()
                        .p_2()
                        .rounded(theme.radius)
                        .bg(theme.danger.opacity(0.08))
                        .border_1()
                        .border_color(theme.danger.opacity(0.35))
                        .text_xs()
                        .text_color(theme.danger)
                        .child("Writes are enabled on a production connection."),
                )
            } else {
                body
            };
            dialog
                .title("Explain Analyze will execute this statement")
                .w(px(540.))
                .child(body)
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().trigger(|button| button.label("Cancel")))
                        .child(confirm_button),
                )
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn confirm_explain_actual(
        &mut self,
        sql: String,
        mode: ExplainMode,
        prod_confirmed: bool,
        dialog_endpoint: EndpointIdentity,
        dialog_database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            return;
        }
        if self.is_read_only() {
            self.report_message(
                StatusMessage::error(
                    "Connection is read-only — cannot run an actual plan for a write statement",
                ),
                cx,
            );
            return;
        }
        if self.endpoint_identity() != dialog_endpoint {
            self.report_message(
                StatusMessage::error("Connection changed — execution plan cancelled"),
                cx,
            );
            return;
        }
        if self.active_database != dialog_database {
            self.report_message(
                StatusMessage::error("Active database changed — execution plan cancelled"),
                cx,
            );
            return;
        }
        if self.writable_prod() && !prod_confirmed {
            self.open_explain_confirmation(sql, mode, window, cx);
            return;
        }
        self.execute_explain(sql, mode, window, cx);
    }

    fn execute_explain(
        &mut self,
        text: String,
        mode: ExplainMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            return;
        }
        let Some(sql_provider) = self
            .connections
            .read(cx)
            .sql_for_database(self.profile.id, self.active_database.as_deref())
        else {
            self.status = RunStatus::Error("Not connected".to_string());
            self.error_seq = self.error_seq.wrapping_add(1);
            cx.notify();
            cx.emit(SqlPanelEvent::SessionChanged);
            return;
        };
        if text.trim().is_empty() {
            return;
        }
        if let Err(err) =
            kestrel_core::ensure_explainable(&text, mode, self.read_only_session, self.dialect())
        {
            self.status = RunStatus::Error(err.to_string());
            self.error_seq = self.error_seq.wrapping_add(1);
            cx.notify();
            cx.emit(SqlPanelEvent::SessionChanged);
            return;
        }

        let token = CancellationToken::new();
        let request = ExplainRequest::new(text, mode)
            .with_timeout(QUERY_TIMEOUT)
            .with_cancel(token.clone())
            .with_read_only(self.read_only_session);

        self.status = RunStatus::Running {
            started: Instant::now(),
        };
        if self.notice.take().is_some() {
            self.notice_seq = self.notice_seq.wrapping_add(1);
        }
        self.start_timer(cx);

        let explain = runtime::spawn_io(cx, async move { sql_provider.explain(request).await });
        let handle = cx.spawn_in(window, async move |this, cx| {
            let outcome = explain.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.running = None;
                this.timer = None;
                this.running_sql = None;
                this.apply_explain_outcome(mode, outcome, window, cx);
                cx.notify();
            });
        });
        self.running = Some((token, handle));
        cx.notify();
    }

    fn apply_explain_outcome(
        &mut self,
        mode: ExplainMode,
        outcome: CoreResult<ExecutionPlan>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match outcome {
            Ok(plan) => {
                let elapsed_ms = match self.status {
                    RunStatus::Running { started } => {
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
                    }
                    _ => 0,
                };
                let plan = Arc::new(plan);
                match &self.plan_view {
                    Some(view) => {
                        view.update(cx, |view, cx| view.set_plan(plan, window, cx));
                    }
                    None => {
                        let view = cx.new(|cx| PlanView::new(plan, window, cx));
                        self.plan_view = Some(view);
                    }
                }
                self.result_tab = ResultTab::Plan;
                self.focus_plan_view(window, cx);
                self.status = RunStatus::Explained { mode, elapsed_ms };
                if self.notice.take().is_some() {
                    self.notice_seq = self.notice_seq.wrapping_add(1);
                }
                self.profiles
                    .update(cx, |model, cx| model.clear_error_status(cx));
            }
            Err(CoreError::Cancelled) => {
                self.status = RunStatus::Cancelled;
            }
            Err(err) => {
                self.status = RunStatus::Error(err.to_string());
                self.error_seq = self.error_seq.wrapping_add(1);
            }
        }
        cx.emit(SqlPanelEvent::SessionChanged);
    }

    /// Executes an explicit SQL string without modifying the editor.
    ///
    /// Multi-statement scripts are split with the same rules as caret-based execution, then run
    /// sequentially in order; each statement that returns a result gets its own result tab.
    fn execute_query_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            return;
        }
        let dialect = self.dialect();
        if self.is_read_only() && !kestrel_core::is_read_only_dialect(&text, dialect) {
            self.report_message(
                StatusMessage::error("Connection is read-only — write statements are blocked"),
                cx,
            );
            return;
        }
        let database = self.active_database.clone();
        let Some(sql_provider) = self.execution_provider(database.as_deref(), cx) else {
            self.status = RunStatus::Error("Not connected".to_string());
            cx.notify();
            cx.emit(SqlPanelEvent::SessionChanged);
            return;
        };

        if text.trim().is_empty() {
            return;
        }

        let statement_dialect = sql_snippets::SqlDialect::from_service_kind(self.profile.kind);
        let split = sql_execution::split_execution_statements(&text, statement_dialect);
        let statements = if split.len() > 1 {
            split
        } else {
            vec![text.clone()]
        };

        self.result_tab = ResultTab::Results;
        let result_database = self.active_database.clone();
        let fallback_sql = statements.first().cloned().unwrap_or_else(|| text.clone());
        let running_table = self.table.clone();
        let token = CancellationToken::new();
        let request_token = token.clone();
        let request_statements = statements;
        let row_limit = self.row_limit;
        let read_only_session = self.read_only_session;
        let resolve_edit_target = !self.is_read_only();

        self.status = RunStatus::Running {
            started: Instant::now(),
        };
        self.table.set_query_running(true, cx);
        if self.notice.take().is_some() {
            self.notice_seq = self.notice_seq.wrapping_add(1);
        }
        self.start_timer(cx);
        self.running_sql = Some((fallback_sql.clone(), result_database.clone()));

        let query = runtime::spawn_io(cx, async move {
            let mut outcomes = Vec::with_capacity(request_statements.len());
            for statement_sql in request_statements {
                if request_token.is_cancelled() {
                    outcomes.push((statement_sql, 0u64, Err(CoreError::Cancelled)));
                    break;
                }
                let started = Instant::now();
                let request = QueryRequest {
                    max_rows: row_limit,
                    ..QueryRequest::new(statement_sql.clone())
                        .with_timeout(QUERY_TIMEOUT)
                        .with_cancel(request_token.clone())
                        .with_read_only(read_only_session)
                        .with_resolve_edit_target(resolve_edit_target)
                };
                let outcome = sql_provider.execute(request).await;
                let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let failed = outcome.is_err();
                outcomes.push((statement_sql, elapsed_ms, outcome));
                if failed {
                    break;
                }
            }
            Ok::<_, CoreError>(outcomes)
        });
        let handle = cx.spawn_in(window, async move |this, cx| {
            let outcome = query.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.running = None;
                this.timer = None;
                this.running_sql = None;
                running_table.set_query_running(false, cx);
                match outcome {
                    Ok(outcomes) => {
                        let mut batch_opened_result_tab = false;
                        for (index, (statement_sql, elapsed_ms, result)) in
                            outcomes.into_iter().enumerate()
                        {
                            let opened = this.apply_query_outcome_for_database(
                                result,
                                result_database.clone(),
                                statement_sql,
                                Some(elapsed_ms),
                                index == 0,
                                !batch_opened_result_tab,
                                window,
                                cx,
                            );
                            batch_opened_result_tab |= opened;
                        }
                    }
                    Err(err) => {
                        this.apply_query_outcome_for_database(
                            Err(err),
                            result_database,
                            fallback_sql,
                            Some(0),
                            true,
                            true,
                            window,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        });

        self.running = Some((token, handle));
        cx.notify();
    }

    /// Builds a result view with its own grid, filter input and subscriptions.
    #[allow(clippy::too_many_arguments)]
    fn make_result_view(
        &self,
        base_sql: String,
        filter: String,
        sql: String,
        result: Arc<TabularResult>,
        duration_ms: u64,
        database: Option<String>,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ResultView {
        let source = parse_single_table_query(&base_sql, self.dialect()).ok();
        let table = ResultTable::new(result.clone(), window, cx);
        table.set_read_only(self.is_read_only(), cx);
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("WHERE condition (e.g. ID = 4)")
                .default_value(filter.clone())
        });
        let filter_subscription = cx.subscribe_in(
            &filter_input,
            window,
            move |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.apply_filter_for_tab(tab_id, window, cx);
                }
            },
        );
        let mut subscriptions = Self::table_subscriptions(&table, window, cx);
        subscriptions.push(filter_subscription);
        let rows = result.row_count();
        let title = result_tab_title(source.as_ref(), tab_id);
        ResultView {
            title,
            base_sql,
            filter,
            sql,
            source,
            result,
            table,
            filter_input,
            rows,
            duration_ms,
            database,
            _subscriptions: subscriptions,
        }
    }

    #[cfg(test)]
    fn apply_query_outcome(
        &mut self,
        outcome: CoreResult<TabularResult>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let result_database = self.active_database.clone();
        self.apply_query_outcome_for_database(
            outcome,
            result_database,
            String::new(),
            None,
            true,
            true,
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_query_outcome_for_database(
        &mut self,
        outcome: CoreResult<TabularResult>,
        result_database: Option<String>,
        sql: String,
        elapsed_ms: Option<u64>,
        replace_unpinned: bool,
        switch_to_output_if_non_tabular: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.result_generation = self.result_generation.wrapping_add(1);
        let opened_result_tab = match outcome {
            Ok(result) => {
                let elapsed_ms = elapsed_ms.unwrap_or_else(|| match self.status {
                    RunStatus::Running { started } => {
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
                    }
                    _ => 0,
                });
                let rows = result.row_count();
                let has_columns = !result.columns.is_empty();
                self.record_output(
                    result_database.clone(),
                    sql.clone(),
                    OutputLogStatus::Success {
                        rows,
                        rows_affected: result.rows_affected,
                        has_columns,
                        duration_ms: elapsed_ms,
                    },
                );
                if replace_unpinned {
                    self.result_tabs
                        .retain(|tab| tab.pinned || tab.has_pending_edits(cx));
                }
                let result = Arc::new(result);
                self.status = RunStatus::Done {
                    elapsed_ms,
                    rows,
                    truncated: result.truncated,
                    rows_affected: result.rows_affected,
                };
                self.result_seq = self.result_seq.wrapping_add(1);
                if self.notice.take().is_some() {
                    self.notice_seq = self.notice_seq.wrapping_add(1);
                }
                self.profiles
                    .update(cx, |model, cx| model.clear_error_status(cx));

                if !has_columns {
                    // Statements that do not return a result set (BEGIN, COMMIT, DDL, DML
                    // without RETURNING) belong in Console Output rather than spawning empty
                    // Result tabs.
                    let active_still_exists = self.active_result_tab_id.is_some_and(|active_id| {
                        self.result_tabs.iter().any(|tab| tab.id == active_id)
                    });
                    if !active_still_exists {
                        self.active_result_tab_id = self.result_tabs.last().map(|tab| tab.id);
                        if self.active_result_tab_id.is_none() {
                            self.last_result = None;
                        }
                    }
                    if switch_to_output_if_non_tabular {
                        self.result_tab = ResultTab::Output;
                    }
                    false
                } else {
                    self.result_tab = ResultTab::Results;
                    let id = self.next_result_tab_id;
                    self.next_result_tab_id = self.next_result_tab_id.wrapping_add(1);
                    let view = self.make_result_view(
                        sql.clone(),
                        String::new(),
                        sql,
                        result,
                        elapsed_ms,
                        result_database,
                        id,
                        window,
                        cx,
                    );
                    let title = view.title.clone();
                    let tab = SqlResultTab {
                        id,
                        title,
                        pinned: false,
                        view,
                        back: Vec::new(),
                        forward: Vec::new(),
                    };
                    self.result_tabs.push(tab);
                    self.active_result_tab_id = Some(id);
                    self.enforce_result_tab_cap(cx);
                    self.select_result_tab(id, cx);
                    true
                }
            }
            Err(CoreError::Cancelled) => {
                self.record_output(result_database, sql, OutputLogStatus::Cancelled);
                self.status = RunStatus::Cancelled;
                false
            }
            Err(err) => {
                let message = err.to_string();
                self.record_output(
                    result_database,
                    sql,
                    OutputLogStatus::Error(message.clone()),
                );
                self.status = RunStatus::Error(message);
                self.error_seq = self.error_seq.wrapping_add(1);
                false
            }
        };
        cx.emit(SqlPanelEvent::SessionChanged);
        opened_result_tab
    }

    fn export(&mut self, format: ExportFormat, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(result) = self.last_result.clone() else {
            return;
        };
        let directory = default_export_dir();
        let receiver = cx.prompt_for_new_path(&directory, Some(format.file_name()));

        cx.spawn(async move |this, cx| {
            let path = match receiver.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(err)) => {
                    let message =
                        StatusMessage::error(format!("Could not open the file picker: {err}"));
                    let _ = this.update(cx, |this, cx| this.report_message(message, cx));
                    return;
                }
            };

            let write = this.update(cx, |_, cx| {
                Self::spawn_export_write(path, format, result, cx)
            });
            let Ok(write) = write else {
                return;
            };
            let outcome = write.await;
            let _ = this.update(cx, |this, cx| this.report_export(format, outcome, cx));
        })
        .detach();
    }

    fn spawn_export_write(
        path: PathBuf,
        format: ExportFormat,
        result: Arc<TabularResult>,
        cx: &mut Context<Self>,
    ) -> Task<CoreResult<()>> {
        runtime::spawn_blocking_io(cx, move || write_export(&path, format, &result))
    }

    fn report_export(
        &mut self,
        format: ExportFormat,
        outcome: CoreResult<()>,
        cx: &mut Context<Self>,
    ) {
        let message = match outcome {
            Ok(()) => StatusMessage::success(format!("Exported {}", format.file_name())),
            Err(err) => StatusMessage::error(format!("Export failed: {err}")),
        };
        self.report_message(message, cx);
    }

    fn report_message(&mut self, message: StatusMessage, cx: &mut Context<Self>) {
        self.notice = Some(message.clone());
        self.notice_seq = self.notice_seq.wrapping_add(1);
        self.profiles.update(cx, |model, cx| {
            model.set_status(message, cx);
        });
        cx.notify();
    }

    fn dialect(&self) -> Dialect {
        match self.profile.kind {
            ServiceKind::Mssql => Dialect::TSql,
            ServiceKind::MySql => Dialect::MySql,
            ServiceKind::ClickHouse => Dialect::ClickHouse,
            _ => Dialect::Postgres,
        }
    }

    fn schema_context(&self, cx: &App) -> Vec<String> {
        let manager = self.connections.read(cx);
        let active_database = self.active_database.clone().or_else(|| {
            manager
                .primary_database(self.profile.id)
                .map(str::to_string)
        });
        let Some(database) = active_database else {
            return Vec::new();
        };
        let mut tables: Vec<String> = manager
            .catalog(self.profile.id)
            .map(|catalog| {
                catalog
                    .tables_in_database(&database)
                    .into_iter()
                    .map(|table| match table.schema.as_deref() {
                        Some(schema) if !schema.is_empty() => format!("{schema}.{}", table.name),
                        _ => table.name,
                    })
                    .collect()
            })
            .unwrap_or_default();
        tables.sort();
        tables.dedup();
        tables
    }

    fn current_sql(&self, cx: &App) -> Option<String> {
        let editor = self.editor.read(cx);
        let selected = editor.selected_value();
        let text = if selected.trim().is_empty() {
            editor.value().to_string()
        } else {
            selected.to_string()
        };
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    fn toggle_ai_bar(&mut self, cx: &mut Context<Self>) {
        self.ai_bar_open = !self.ai_bar_open;
        if !self.ai_bar_open {
            self.stop_ai();
            self.ai_response = None;
            self.ai_error = None;
        }
        cx.notify();
    }

    fn cancel_ai(&mut self, cx: &mut Context<Self>) {
        self.stop_ai();
        cx.notify();
    }

    fn dismiss_ai_card(&mut self, cx: &mut Context<Self>) {
        self.ai_response = None;
        self.ai_error = None;
        cx.notify();
    }

    fn replace_editor_sql(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.set_value(sql.to_string(), window, cx);
            editor.focus(window, cx);
        });
        cx.notify();
        cx.emit(SqlPanelEvent::SessionChanged);
    }

    fn start_ai(&mut self, mode: SqlAssistMode, cx: &mut Context<Self>) {
        if self.ai_running.is_some() {
            return;
        }
        let ai = AppServices::global(cx).ai.clone();
        if !ai.is_configured() {
            self.ai_response = None;
            self.ai_error =
                Some("AI is not configured. Open AI settings from the title bar.".to_string());
            cx.notify();
            return;
        }

        let prompt_text = self.ai_prompt.read(cx).value().trim().to_string();
        let current_sql = self.current_sql(cx);
        let last_error = match &self.status {
            RunStatus::Error(message) => Some(message.clone()),
            _ => None,
        };
        let (prompt, error_message) = match mode {
            SqlAssistMode::Generate => {
                if prompt_text.is_empty() {
                    self.ai_response = None;
                    self.ai_error = Some("Describe the SQL you want to generate.".to_string());
                    cx.notify();
                    return;
                }
                (prompt_text, None)
            }
            SqlAssistMode::FixError => {
                let Some(error) = last_error else {
                    self.ai_response = None;
                    self.ai_error = Some("There is no failed query to fix.".to_string());
                    cx.notify();
                    return;
                };
                if current_sql.is_none() {
                    self.ai_response = None;
                    self.ai_error =
                        Some("Write a SQL query before asking AI to fix it.".to_string());
                    cx.notify();
                    return;
                }
                let prompt = if prompt_text.is_empty() {
                    "Fix the error in this SQL query.".to_string()
                } else {
                    prompt_text
                };
                (prompt, Some(error))
            }
            SqlAssistMode::Explain => {
                if current_sql.is_none() {
                    self.ai_response = None;
                    self.ai_error = Some("Write or select SQL for AI to explain.".to_string());
                    cx.notify();
                    return;
                }
                let prompt = if prompt_text.is_empty() {
                    "Explain this SQL query.".to_string()
                } else {
                    prompt_text
                };
                (prompt, None)
            }
        };

        let request = SqlAssistRequest {
            dialect: self.dialect(),
            mode,
            prompt,
            current_sql,
            error_message,
            schema_context: self.schema_context(cx),
        };
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        self.ai_response = None;
        self.ai_error = None;

        let task = runtime::spawn_io(cx, async move { ai.assist_sql(request, token).await });
        let handle = cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |this, cx| {
                this.ai_running = None;
                match outcome {
                    Ok(response) => {
                        this.ai_response = Some(response);
                        this.ai_error = None;
                    }
                    Err(CoreError::Cancelled) => {}
                    Err(err) => {
                        this.ai_response = None;
                        this.ai_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        });
        self.ai_running = Some((cancel, handle));
        cx.notify();
    }

    fn show_local_notice(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.notice = Some(StatusMessage {
            text: text.into(),
            is_error: false,
        });
        self.notice_seq = self.notice_seq.wrapping_add(1);
        cx.notify();
    }

    fn writable_prod(&self) -> bool {
        self.profile.environment == Environment::Prod && !self.is_read_only()
    }

    fn begin_cell_edit(
        &mut self,
        row_ix: usize,
        data_col: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() {
            self.show_local_notice("Wait for the running query to finish", cx);
            return;
        }
        if self.table.has_active_editor(cx) {
            self.table.commit_active_editor(window, cx);
        }
        if let Err(message) = self.table.start_cell_edit(row_ix, data_col, window, cx) {
            self.show_local_notice(message, cx);
        }
    }

    fn on_start_cell_edit(
        &mut self,
        _: &StartCellEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() {
            self.show_local_notice("Wait for the running query to finish", cx);
            return;
        }
        self.table.commit_active_editor(window, cx);
        if let Err(message) = self.table.start_selected_cell_edit(window, cx) {
            self.show_local_notice(message, cx);
        }
    }

    fn on_set_cell_null(&mut self, _: &SetCellNull, _: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            self.show_local_notice("Wait for the running query to finish", cx);
            return;
        }
        if self.table.has_active_editor(cx) {
            return;
        }
        if let Err(message) = self.table.set_selected_cell_null(cx) {
            self.show_local_notice(message, cx);
        }
    }

    fn current_edit_batch(&self, cx: &App) -> CoreResult<(EditBatch, String)> {
        let result = self
            .last_result
            .as_ref()
            .ok_or_else(|| CoreError::Query("no query result to edit".to_string()))?;
        let Editability::Editable(target) = &result.editability else {
            return Err(CoreError::Query(match &result.editability {
                Editability::Unavailable(reason) => reason.clone(),
                _ => "inline editing is not available for this result".to_string(),
            }));
        };
        let target: Arc<EditTarget> = target.clone();
        let edits = self.table.edits(cx);
        let batch = edits.to_batch(result, target, self.is_read_only())?;
        let sql = EditBuffer::preview_sql(&batch)?;
        Ok((batch, sql))
    }

    fn open_dml_preview_for_edits(
        &mut self,
        require_prod_confirmation: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() {
            return;
        }
        self.table.commit_active_editor(window, cx);
        if self.table.pending_edit_count(cx) == 0 {
            return;
        }
        let (batch, sql) = match self.current_edit_batch(cx) {
            Ok(prepared) => prepared,
            Err(err) => {
                self.report_message(
                    StatusMessage::error(format!("Cannot preview changes: {err}")),
                    cx,
                );
                return;
            }
        };
        let dialect = batch.target.dialect;
        let edit_count: usize = batch.rows.iter().map(|row| row.cells.len()).sum();
        let row_count = batch.rows.len();
        let panel = cx.entity().downgrade();
        let prod_confirmed = require_prod_confirmation;
        crate::dialogs::open_dml_preview_dialog(
            sql,
            dialect,
            edit_count,
            row_count,
            require_prod_confirmation,
            move |window, cx| {
                let _ = panel.update(cx, |panel, cx| {
                    panel.execute_submit(prod_confirmed, window, cx);
                });
            },
            window,
            cx,
        );
        cx.notify();
    }

    fn on_submit_clicked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            return;
        }
        self.table.commit_active_editor(window, cx);
        if self.table.pending_edit_count(cx) == 0 {
            return;
        }
        if self.writable_prod() {
            self.open_dml_preview_for_edits(true, window, cx);
        } else {
            self.execute_submit(false, window, cx);
        }
    }

    fn on_revert_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.table.is_submitting(cx) {
            return;
        }
        self.table.commit_active_editor(window, cx);
        if self.table.pending_edit_count(cx) == 0 {
            return;
        }
        self.table.revert_edits(cx);
        self.show_local_notice("Reverted pending changes", cx);
    }

    fn execute_submit(
        &mut self,
        prod_confirmed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() || self.table.is_submitting(cx) {
            return;
        }
        self.table.commit_active_editor(window, cx);
        if self.is_read_only() {
            self.table.reset_editing_state(cx);
            self.table.set_submitting(false, cx);
            self.report_message(
                StatusMessage::error("Connection is read-only — pending edits cleared"),
                cx,
            );
            return;
        }
        if self.table.pending_edit_count(cx) == 0 {
            return;
        }
        if self.writable_prod() && !prod_confirmed {
            self.open_dml_preview_for_edits(true, window, cx);
            return;
        }
        let (batch, _) = match self.current_edit_batch(cx) {
            Ok(prepared) => prepared,
            Err(err) => {
                self.report_message(
                    StatusMessage::error(format!("Cannot submit changes: {err}")),
                    cx,
                );
                return;
            }
        };
        let edits = self.table.edits(cx);
        let dirty_rows: Vec<usize> = edits.dirty_rows().into_iter().collect();
        let targets: Vec<(usize, Vec<usize>)> = dirty_rows
            .into_iter()
            .zip(batch.rows.iter())
            .map(|(row_ix, row)| {
                (
                    row_ix,
                    row.cells.iter().map(|cell| cell.col).collect::<Vec<_>>(),
                )
            })
            .collect();
        let submitted_edits: usize = batch.rows.iter().map(|row| row.cells.len()).sum();

        self.table.set_submitting(true, cx);
        let Some(provider) = self
            .connections
            .read(cx)
            .sql_for_database(self.profile.id, self.result_database.as_deref())
        else {
            self.table.set_submitting(false, cx);
            self.report_message(
                StatusMessage::error("Not connected — cannot submit changes"),
                cx,
            );
            return;
        };
        let result_generation = self.result_generation;
        let task = runtime::spawn_io(cx, async move { provider.apply_edits(batch).await });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |this, cx| {
                this.finish_submit(outcome, targets, submitted_edits, result_generation, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn finish_submit(
        &mut self,
        outcome: CoreResult<EditOutcome>,
        targets: Vec<(usize, Vec<usize>)>,
        submitted_edits: usize,
        result_generation: u64,
        cx: &mut Context<Self>,
    ) {
        self.table.set_submitting(false, cx);
        for tab in &self.result_tabs {
            tab.view.table.set_submitting(false, cx);
            for view in &tab.back {
                view.table.set_submitting(false, cx);
            }
            for view in &tab.forward {
                view.table.set_submitting(false, cx);
            }
        }
        if self.result_generation != result_generation {
            cx.notify();
            return;
        }
        match outcome {
            Ok(outcome) => {
                let mut updated = self.last_result.as_deref().cloned();
                let mut readbacks = Vec::new();
                if let Some(result) = updated.as_mut() {
                    for (index, (row_ix, cols)) in targets.iter().enumerate() {
                        let Some(values) = outcome.rows.get(index) else {
                            continue;
                        };
                        for (col_index, &data_col) in cols.iter().enumerate() {
                            let Some(value) = values.get(col_index) else {
                                continue;
                            };
                            if let Some(cell) = result
                                .rows
                                .get_mut(*row_ix)
                                .and_then(|row| row.get_mut(data_col))
                            {
                                *cell = value.clone();
                            }
                            readbacks.push((*row_ix, data_col, value.clone()));
                        }
                    }
                }
                if let Some(result) = updated {
                    self.update_active_result(Arc::new(result));
                }
                self.table.apply_readback(&readbacks, cx);
                self.table.revert_edits(cx);
                let message = if submitted_edits == 1 {
                    "Submitted 1 change".to_string()
                } else {
                    format!("Submitted {submitted_edits} changes")
                };
                self.report_message(StatusMessage::success(message), cx);
            }
            Err(err) => match &err {
                CoreError::EditConflict { row, .. } => {
                    let conflict_row = targets.get(*row).map(|(row_ix, _)| *row_ix).unwrap_or(*row);
                    self.table.select_row(conflict_row, cx);
                    self.report_message(
                        StatusMessage::error(format!(
                            "Row {} changed concurrently or no longer exists",
                            conflict_row + 1
                        )),
                        cx,
                    );
                }
                CoreError::CommitUnknown(detail) => {
                    self.report_message(
                        StatusMessage::error(format!(
                            "Commit outcome unknown: {detail}; re-run the query before retrying."
                        )),
                        cx,
                    );
                }
                _ => {
                    self.report_message(StatusMessage::error(err.to_string()), cx);
                }
            },
        }
        cx.notify();
    }

    fn copy_selection_to_clipboard(&mut self, cx: &mut Context<Self>) -> bool {
        let row_selected = self.table.selected_row(cx).is_some();
        if self.table.copy_selected_cell(cx).is_none() {
            return false;
        }
        let message = if row_selected {
            "Copied row to clipboard"
        } else {
            "Copied cell to clipboard"
        };
        self.report_message(StatusMessage::success(message), cx);
        true
    }

    fn render_result_toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let edit_count = self.table.pending_edit_count(cx);
        let has_edits = edit_count > 0;
        let submitting = self.table.is_submitting(cx);
        let query_running = self.running.is_some();
        let edit_actions_enabled = has_edits && !submitting && !query_running;
        let can_set_null =
            self.table.can_set_selected_cell_null(cx) && !submitting && !query_running;
        let can_copy =
            self.table.selected_cell(cx).is_some() || self.table.selected_row(cx).is_some();
        let nav_ready = !query_running && !submitting;
        let active_view = self.active_result_tab_id.and_then(|tab_id| {
            self.result_tabs
                .iter()
                .find(|tab| tab.id == tab_id)
                .map(|tab| {
                    let typed = tab.view.filter_input.read(cx).value().to_string();
                    (
                        tab.back.is_empty(),
                        tab.forward.is_empty(),
                        tab.view.source.is_some(),
                        tab.view.filter_input.clone(),
                        tab.view.filter.clone(),
                        typed,
                    )
                })
        });
        let (can_go_back, can_go_forward, filter_slot) = match active_view {
            Some((back_empty, forward_empty, has_source, input, applied, typed)) => (
                !back_empty && nav_ready,
                !forward_empty && nav_ready,
                has_source.then_some((input, applied, typed)),
            ),
            None => (false, false, None),
        };

        let mut left =
            h_flex()
                .min_w_0()
                .flex_1()
                .gap_1()
                .items_center()
                .child(
                    Button::new("result-nav-back")
                        .ghost()
                        .small()
                        .compact()
                        .debug_selector(|| "result-nav-back".to_string())
                        .icon(
                            Icon::from(Lucide::ArrowLeft)
                                .small()
                                .text_color(if can_go_back {
                                    theme.foreground
                                } else {
                                    theme.muted_foreground.opacity(0.45)
                                }),
                        )
                        .tooltip(format!(
                            "Back ({})",
                            shortcuts::label(shortcuts::RESULT_BACK)
                        ))
                        .accessibility_label(format!(
                            "Back ({})",
                            shortcuts::label(shortcuts::RESULT_BACK)
                        ))
                        .disabled(!can_go_back)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.go_back(window, cx);
                        })),
                )
                .child(
                    Button::new("result-nav-forward")
                        .ghost()
                        .small()
                        .compact()
                        .debug_selector(|| "result-nav-forward".to_string())
                        .icon(Icon::from(Lucide::ArrowRight).small().text_color(
                            if can_go_forward {
                                theme.foreground
                            } else {
                                theme.muted_foreground.opacity(0.45)
                            },
                        ))
                        .tooltip(format!(
                            "Forward ({})",
                            shortcuts::label(shortcuts::RESULT_FORWARD)
                        ))
                        .accessibility_label(format!(
                            "Forward ({})",
                            shortcuts::label(shortcuts::RESULT_FORWARD)
                        ))
                        .disabled(!can_go_forward)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.go_forward(window, cx);
                        })),
                )
                .child(toolbar_divider(theme.border))
                .child(
                    Button::new("sql-revert-edits")
                        .ghost()
                        .small()
                        .debug_selector(|| "sql-revert-edits".to_string())
                        .icon(Icon::from(Lucide::Undo2).small().text_color(
                            if edit_actions_enabled {
                                theme.foreground
                            } else {
                                theme.muted_foreground.opacity(0.45)
                            },
                        ))
                        .tooltip("Revert pending changes")
                        .accessibility_label("Revert pending changes")
                        .disabled(!edit_actions_enabled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.on_revert_edits(window, cx);
                        })),
                )
                .child(
                    Button::new("sql-dml-preview")
                        .ghost()
                        .small()
                        .debug_selector(|| "sql-dml-preview".to_string())
                        .icon(
                            Icon::from(Lucide::Eye)
                                .small()
                                .text_color(if edit_actions_enabled {
                                    theme.foreground
                                } else {
                                    theme.muted_foreground.opacity(0.45)
                                }),
                        )
                        .tooltip("Preview DML SQL")
                        .accessibility_label("Preview DML SQL")
                        .disabled(!edit_actions_enabled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            let require_prod_confirmation = this.writable_prod();
                            this.open_dml_preview_for_edits(require_prod_confirmation, window, cx);
                        })),
                )
                .child(
                    Button::new("sql-submit-edits")
                        .ghost()
                        .small()
                        .debug_selector(|| "sql-submit-edits".to_string())
                        .icon(Icon::from(Lucide::ArrowUp).small().text_color(
                            if edit_actions_enabled {
                                theme.success
                            } else {
                                theme.muted_foreground.opacity(0.45)
                            },
                        ))
                        .tooltip("Submit changes")
                        .accessibility_label("Submit changes")
                        .disabled(!edit_actions_enabled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.on_submit_clicked(window, cx);
                        })),
                );

        if has_edits {
            let count_label = if submitting {
                "Submitting...".to_string()
            } else if edit_count == 1 {
                "1 edit".to_string()
            } else {
                format!("{edit_count} edits")
            };
            left = left.child(
                div()
                    .id("sql-edit-count")
                    .debug_selector(|| "sql-edit-count".to_string())
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(theme.radius)
                    .bg(theme.primary.opacity(0.12))
                    .text_xs()
                    .text_color(theme.primary)
                    .child(count_label),
            );
        }

        left = left
            .child(toolbar_divider(theme.border))
            .child(
                Button::new("sql-set-null")
                    .ghost()
                    .xsmall()
                    .compact()
                    .debug_selector(|| "sql-set-null".to_string())
                    .label("Set NULL")
                    .tooltip(format!(
                        "Set selected cell to NULL ({})",
                        shortcuts::label(shortcuts::SET_CELL_NULL)
                    ))
                    .accessibility_label("Set selected cell to NULL")
                    .disabled(!can_set_null)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.table.commit_active_editor(window, cx);
                        if let Err(message) = this.table.set_selected_cell_null(cx) {
                            this.show_local_notice(message, cx);
                        }
                    })),
            )
            .child(
                Button::new("sql-copy-cell")
                    .ghost()
                    .small()
                    .debug_selector(|| "sql-copy-cell".to_string())
                    .icon(Icon::from(Lucide::Copy).small().text_color(if can_copy {
                        theme.foreground
                    } else {
                        theme.muted_foreground.opacity(0.45)
                    }))
                    .tooltip(format!(
                        "Copy selected cell ({})",
                        shortcuts::label(shortcuts::COPY_CELL)
                    ))
                    .accessibility_label("Copy selected cell")
                    .disabled(!can_copy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.table.commit_active_editor(window, cx);
                        this.copy_selection_to_clipboard(cx);
                    })),
            );

        if let Some((filter_input, applied_filter, typed)) = filter_slot {
            let clear_disabled = typed.is_empty() && applied_filter.is_empty();
            left = left.child(toolbar_divider(theme.border)).child(
                h_flex()
                    .flex_1()
                    .min_w(px(140.))
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("WHERE"),
                    )
                    .child(
                        div()
                            .id("result-where-input")
                            .debug_selector(|| "result-where-input".to_string())
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&filter_input).small().w_full()),
                    )
                    .child(
                        Button::new("result-where-apply")
                            .ghost()
                            .xsmall()
                            .compact()
                            .debug_selector(|| "result-where-apply".to_string())
                            .icon(Icon::from(Lucide::Play).xsmall().text_color(theme.success))
                            .tooltip("Apply filter")
                            .accessibility_label("Apply filter")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.apply_result_filter(window, cx);
                            })),
                    )
                    .child(
                        Button::new("result-where-clear")
                            .ghost()
                            .xsmall()
                            .compact()
                            .debug_selector(|| "result-where-clear".to_string())
                            .icon(Icon::from(Lucide::Close).xsmall().text_color(
                                if clear_disabled {
                                    theme.muted_foreground.opacity(0.45)
                                } else {
                                    theme.foreground
                                },
                            ))
                            .tooltip("Clear filter")
                            .accessibility_label("Clear filter")
                            .disabled(clear_disabled)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_result_filter(window, cx);
                            })),
                    ),
            );
        }

        let right: AnyElement = if self.is_read_only() {
            lock_badge(
                "Read-only".to_string(),
                "Read-only connection — editing is disabled".to_string(),
                &theme,
            )
        } else {
            match self.table.editability(cx) {
                Editability::Editable(target) => {
                    let target_label = format!("{}.{}", target.schema, target.table);
                    Button::new("sql-edit-target")
                        .ghost()
                        .xsmall()
                        .compact()
                        .tab_stop(false)
                        .debug_selector(|| "sql-edit-target".to_string())
                        .text_color(theme.muted_foreground)
                        .label(truncate_reason(&target_label, 40))
                        .tooltip("Double-click a cell or press F2 to edit")
                        .into_any_element()
                }
                Editability::Unavailable(reason) => {
                    lock_badge(truncate_reason(&reason, 44), reason, &theme)
                }
                Editability::Unknown => div().into_any_element(),
            }
        };

        h_flex()
            .id("sql-result-toolbar")
            .debug_selector(|| "sql-result-toolbar".to_string())
            .h(px(30.))
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .gap_2()
            .px_2()
            .bg(theme.secondary.opacity(0.35))
            .border_b_1()
            .border_color(theme.border)
            .child(left)
            .child(h_flex().flex_shrink_0().items_center().gap_1().child(right))
            .into_any_element()
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let status = self.session_status(cx);
        let connected = status == ConnectionStatus::Ready;
        let running = matches!(self.status, RunStatus::Running { .. });
        let submitting = self.table.is_submitting(cx);
        let can_run = connected && !running && !submitting;
        let can_export = self.last_result.is_some();
        let has_pending_edits = self.table.pending_edit_count(cx) > 0;
        let csv_tooltip = if has_pending_edits {
            "Export CSV (reflects the original query result; pending edits are not included until submitted)"
        } else {
            "Export CSV"
        };
        let json_tooltip = if has_pending_edits {
            "Export JSON (reflects the original query result; pending edits are not included until submitted)"
        } else {
            "Export JSON"
        };

        let is_dark = theme.is_dark();
        let run_bg = if is_dark {
            rgb(0x38bdf8)
        } else {
            rgb(0x0284c7)
        };
        let run_hover = if is_dark {
            rgb(0x7dd3fc)
        } else {
            rgb(0x0369a1)
        };
        let run_active = if is_dark {
            rgb(0x0ea5e9)
        } else {
            rgb(0x075985)
        };
        let run_fg = if is_dark {
            rgb(0x07131e)
        } else {
            rgb(0xffffff)
        };

        let run_control: AnyElement =
            if running {
                let stop_bg = rgb(0xef4444);
                let stop_hover = rgb(0xf87171);
                let stop_active = rgb(0xdc2626);
                let stop_fg = rgb(0xffffff);
                Button::new("sql-cancel")
                    .text()
                    .rounded_full()
                    .h(px(26.))
                    .debug_selector(|| "sql-cancel".to_string())
                    .tooltip("Cancel query (Esc)")
                    .accessibility_label("Cancel query")
                    .on_click(cx.listener(|this, _, _, cx| this.cancel_query(cx)))
                    .child(
                        div()
                            .id("sql-cancel-pill")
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
                            .bg(stop_bg)
                            .text_color(stop_fg)
                            .cursor_pointer()
                            .hover(|this| this.bg(stop_hover))
                            .active(|this| this.bg(stop_active))
                            .child(div().flex().items_center().justify_center().child(
                                Icon::from(Lucide::Square).size(px(11.)).text_color(stop_fg),
                            ))
                            .child(div().child("Stop")),
                    )
                    .into_any_element()
            } else {
                Button::new("sql-run")
                    .text()
                    .rounded_full()
                    .h(px(26.))
                    .debug_selector(|| "sql-run".to_string())
                    .tooltip(format!(
                        "Run query ({})",
                        shortcuts::label(shortcuts::RUN_QUERY)
                    ))
                    .accessibility_label("Run query")
                    .disabled(!can_run)
                    .on_click(cx.listener(|this, _, window, cx| this.run_query(window, cx)))
                    .child(
                        div()
                            .id("sql-run-pill")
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
                            .bg(run_bg)
                            .text_color(run_fg)
                            .when(can_run, |this| {
                                this.cursor_pointer()
                                    .hover(|this| this.bg(run_hover))
                                    .active(|this| this.bg(run_active))
                            })
                            .when(!can_run, |this| this.opacity(0.45).cursor_default())
                            .child(
                                div().flex().items_center().justify_center().child(
                                    Icon::from(Lucide::Play).size(px(12.)).text_color(run_fg),
                                ),
                            )
                            .child(div().child("Run")),
                    )
                    .into_any_element()
            };

        let left = h_flex()
            .min_w_0()
            .flex_shrink_0()
            .gap_1p5()
            .items_center()
            .child(run_control)
            // The MySQL and ClickHouse providers have no execution plans yet.
            .children(
                (!matches!(self.dialect(), Dialect::MySql | Dialect::ClickHouse))
                    .then(|| self.render_explain_menu(can_run, cx)),
            )
            .child(self.render_execution_mode_menu(cx))
            .child(toolbar_divider(theme.border))
            .child(
                Button::new("sql-ai-toggle")
                    .ghost()
                    .xsmall()
                    .icon(Icon::from(Lucide::Sparkles))
                    .label("AI")
                    .tooltip("Open AI Copilot")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let focus = this.agent_focus(cx);
                        cx.emit(SqlPanelEvent::OpenCopilot {
                            focus,
                            prompt: None,
                        });
                    })),
            )
            .child(toolbar_divider(theme.border))
            .child(self.render_page_size_menu(cx))
            .child(toolbar_divider(theme.border))
            .child(
                Button::new("sql-export-csv")
                    .ghost()
                    .xsmall()
                    .icon(Icon::from(Lucide::Download))
                    .label("CSV")
                    .tooltip(csv_tooltip)
                    .disabled(!can_export)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.export(ExportFormat::Csv, window, cx);
                    })),
            )
            .child(
                Button::new("sql-export-json")
                    .ghost()
                    .xsmall()
                    .icon(Icon::from(Lucide::Download))
                    .label("JSON")
                    .tooltip(json_tooltip)
                    .disabled(!can_export)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.export(ExportFormat::Json, window, cx);
                    })),
            );

        let toolbar_bg = self
            .profile
            .color
            .map(|color| connection_color::toolbar_tint(color, theme.is_dark()))
            .unwrap_or_else(|| theme.secondary.opacity(0.45));

        h_flex()
            .id("sql-toolbar")
            .debug_selector(|| "sql-toolbar".to_string())
            .h(TOOLBAR_HEIGHT)
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .overflow_hidden()
            .justify_between()
            .items_center()
            .gap_2()
            .px_2()
            .bg(toolbar_bg)
            .border_b_1()
            .border_color(theme.border)
            .child(left)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_1p5()
                    .items_center()
                    .child(self.render_result_orientation_toggle(cx))
                    .child(self.render_db_switcher(cx)),
            )
            .into_any_element()
    }

    /// Compact toggle between bottom-docked and right-docked results.
    fn render_result_orientation_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let (icon, tooltip) = match self.result_orientation {
            ResultSplitOrientation::Bottom => (IconName::PanelRight, "Dock results on right"),
            ResultSplitOrientation::Right => (IconName::PanelBottom, "Dock results at bottom"),
        };
        Button::new("sql-toggle-result-orientation")
            .ghost()
            .small()
            .compact()
            .debug_selector(|| "sql-toggle-result-orientation".to_string())
            .tooltip(tooltip)
            .accessibility_label(tooltip)
            .icon(icon)
            .on_click(cx.listener(|this, _, _, cx| {
                let next = match this.result_orientation {
                    ResultSplitOrientation::Bottom => ResultSplitOrientation::Right,
                    ResultSplitOrientation::Right => ResultSplitOrientation::Bottom,
                };
                this.result_orientation = next;
                cx.emit(SqlPanelEvent::ToggleResultOrientation);
                cx.notify();
            }))
            .into_any_element()
    }

    /// Compact Explain dropdown offering estimated and actual execution plans.
    fn render_explain_menu(&self, can_run: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let panel = cx.entity().downgrade();
        let icon_color = if can_run {
            theme.foreground
        } else {
            theme.muted_foreground.opacity(0.45)
        };
        let text_color = if can_run {
            theme.foreground
        } else {
            theme.muted_foreground.opacity(0.45)
        };

        Button::new("sql-explain")
            .ghost()
            .small()
            .debug_selector(|| "sql-explain".to_string())
            .tooltip("Explain query plan")
            .accessibility_label("Explain query plan")
            .disabled(!can_run)
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(Icon::from(Lucide::Activity).xsmall().text_color(icon_color))
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(text_color)
                            .child("Explain"),
                    )
                    .child(
                        Icon::from(Lucide::ChevronDown)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    ),
            )
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                let estimated_panel = panel.clone();
                let actual_panel = panel.clone();
                menu.label("Execution Plan")
                    .min_w(px(360.))
                    .item(
                        PopupMenuItem::element(|_window, cx| {
                            let theme = cx.theme();
                            v_flex()
                                .gap_0p5()
                                .py(px(2.))
                                .child(div().text_sm().font_medium().child("Explain"))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(
                                            "Estimated plan — does not run query (uses a dedicated connection)",
                                        ),
                                )
                        })
                        .accessibility_label("Explain")
                        .on_click(move |_, window, cx| {
                            let _ = estimated_panel.update(cx, |this, cx| {
                                this.request_explain(ExplainMode::Estimated, window, cx);
                            });
                        }),
                    )
                    .item(
                        PopupMenuItem::element(|_window, cx| {
                            let theme = cx.theme();
                            v_flex()
                                .gap_0p5()
                                .py(px(2.))
                                .child(div().text_sm().font_medium().child("Explain Analyze"))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(
                                            "Actual plan — runs query then rolls back (uses a dedicated connection)",
                                        ),
                                )
                        })
                        .accessibility_label("Explain Analyze")
                        .on_click(move |_, window, cx| {
                            let _ = actual_panel.update(cx, |this, cx| {
                                this.request_explain(ExplainMode::Actual, window, cx);
                            });
                        }),
                    )
            })
            .into_any_element()
    }

    /// Compact execution scope dropdown for `Ctrl+Enter`, persisted across sessions.
    fn render_execution_mode_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let current_mode = self.execution_mode;
        let panel = cx.entity().downgrade();

        Button::new("sql-execution-mode")
            .ghost()
            .small()
            .debug_selector(|| "sql-execution-mode".to_string())
            .tooltip(format!(
                "{} execution mode",
                shortcuts::label(shortcuts::RUN_QUERY)
            ))
            .accessibility_label(format!("Execution mode: {}", current_mode.label()))
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Icon::from(Lucide::Layers)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(theme.foreground)
                            .child(current_mode.short_label()),
                    )
                    .child(
                        Icon::from(Lucide::ChevronDown)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    ),
            )
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                let mut menu = menu
                    .label(format!(
                        "Execute on {}",
                        shortcuts::label(shortcuts::RUN_QUERY)
                    ))
                    .min_w(px(190.));
                for mode in QueryExecutionMode::ALL {
                    let item_panel = panel.clone();
                    menu = menu.item(
                        PopupMenuItem::new(mode.label())
                            .checked(mode == current_mode)
                            .on_click(move |_, _, cx| {
                                crate::theme::persist_sql_execution_mode(mode, cx);
                                let _ = item_panel.update(cx, |this, cx| {
                                    this.set_execution_mode(mode, cx);
                                });
                            }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    /// DataGrip-style page size dropdown with persisted default.
    fn render_page_size_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let current_limit = self.row_limit;
        let default_limit = self.default_limit;
        let panel = cx.entity().downgrade();

        Button::new("sql-page-size")
            .ghost()
            .small()
            .debug_selector(|| "sql-page-size".to_string())
            .tooltip("Page size (rows per query)")
            .accessibility_label(format!("Page size: {}", format_page_size(current_limit)))
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Limit:"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(theme.foreground)
                            .child(format_page_size(current_limit)),
                    )
                    .child(
                        Icon::from(Lucide::ChevronDown)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    ),
            )
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                let mut menu = menu.label("Page Size").min_w(px(190.));
                for limit in PAGE_SIZE_PRESETS {
                    let mut label = format_page_size(limit);
                    if limit == default_limit {
                        label.push_str(" (Default)");
                    }
                    let item_panel = panel.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(limit == current_limit)
                            .on_click(move |_, _, cx| {
                                let _ = item_panel.update(cx, |this, cx| {
                                    this.row_limit = limit;
                                    cx.notify();
                                });
                            }),
                    );
                }
                let item_panel = panel.clone();
                menu.separator()
                    .item(
                        PopupMenuItem::new("Set as Default").on_click(move |_, _, cx| {
                            crate::theme::persist_sql_page_size(current_limit, cx);
                            let _ = item_panel.update(cx, |this, cx| {
                                this.default_limit = current_limit;
                                cx.notify();
                            });
                        }),
                    )
            })
            .into_any_element()
    }

    /// Direct database switcher pill on the right side of the toolbar.
    fn render_db_switcher(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let accent = env_style::accent_color(self.profile.environment, cx);
        let active_database = self
            .active_database
            .clone()
            .or_else(|| {
                self.connections
                    .read(cx)
                    .primary_database(self.profile.id)
                    .map(str::to_string)
            })
            .or_else(|| self.profile.database.clone());
        let connections = self.connections.clone();
        let open_connections = self.connections.clone();
        let id = self.profile.id;
        let panel = cx.entity().downgrade();
        let active_for_menu = active_database.clone();

        Button::new("sql-db-switcher")
            .outline()
            .small()
            .debug_selector(|| "sql-db-switcher".to_string())
            .tooltip("Switch database")
            .accessibility_label(match &active_database {
                Some(database) => format!("Database: {} / {database}", self.profile.name),
                None => format!("Database: {}", self.profile.name),
            })
            .child(div().size(px(6.)).rounded_full().flex_shrink_0().bg(accent))
            .child(
                Icon::from(Lucide::Database)
                    .xsmall()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .text_xs()
                    .max_w(px(140.))
                    .truncate()
                    .whitespace_nowrap()
                    .text_color(theme.muted_foreground)
                    .child(self.profile.name.clone()),
            )
            .when_some(active_database.clone(), |this, database| {
                this.child(
                    div()
                        .text_xs()
                        .font_medium()
                        .min_w_0()
                        .max_w(px(160.))
                        .truncate()
                        .whitespace_nowrap()
                        .text_color(theme.foreground)
                        .child(database),
                )
            })
            .child(
                Icon::from(Lucide::ChevronDown)
                    .xsmall()
                    .text_color(theme.muted_foreground),
            )
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
                let databases = connections
                    .read(cx)
                    .catalog(id)
                    .map(|catalog| catalog.databases().clone())
                    .unwrap_or(Loadable::NotLoaded);
                let mut menu = menu.label("Database").min_w(px(200.));
                match databases {
                    Loadable::Loaded(databases, _) => {
                        for database in databases {
                            let checked = active_for_menu.as_deref() == Some(database.as_str());
                            let item_panel = panel.clone();
                            let selected = database.clone();
                            menu =
                                menu.item(PopupMenuItem::new(database).checked(checked).on_click(
                                    move |_, _, cx| {
                                        let selected = selected.clone();
                                        let _ = item_panel.update(cx, |this, cx| {
                                            this.set_active_database(Some(selected), cx);
                                        });
                                    },
                                ));
                        }
                    }
                    Loadable::NotLoaded | Loadable::Loading => {
                        menu = menu.item(PopupMenuItem::new("Loading databases…").disabled(true));
                    }
                    Loadable::Failed(error) => {
                        menu = menu.item(
                            PopupMenuItem::new(format!("Could not load databases: {error}"))
                                .disabled(true),
                        );
                    }
                }
                let refresh_connections = connections.clone();
                menu.separator().item(
                    PopupMenuItem::new("Refresh databases")
                        .icon(Lucide::RefreshCw)
                        .on_click(move |_, _, cx| {
                            refresh_connections.update(cx, |manager, cx| {
                                manager.refresh(id, CatalogScope::Databases, cx);
                            });
                        }),
                )
            })
            .on_open_change(move |open, _, cx| {
                if *open {
                    open_connections.update(cx, |manager, cx| {
                        manager.load_databases(id, cx);
                    });
                }
            })
            .into_any_element()
    }

    fn render_editor(&mut self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .key_context("SqlEditor")
            .size_full()
            .on_action(cx.listener(Self::on_expand_snippet))
            .on_action(cx.listener(Self::on_show_completions))
            .on_action(cx.listener(Self::on_show_object_info))
            .child(Editor::new(&self.editor).bordered(false).h(relative(1.)))
            .into_any_element()
    }

    fn render_ai_bar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let running = self.ai_running.is_some();
        let can_fix = matches!(self.status, RunStatus::Error(_));
        h_flex()
            .id("sql-ai-bar")
            .debug_selector(|| "sql-ai-bar".to_string())
            .w_full()
            .flex_shrink_0()
            .gap_1p5()
            .items_center()
            .px_2()
            .py_1p5()
            .bg(theme.primary.opacity(0.06))
            .border_b_1()
            .border_color(theme.border)
            .child(
                Icon::from(Lucide::Sparkles)
                    .small()
                    .text_color(theme.primary),
            )
            .child(
                Input::new(&self.ai_prompt)
                    .small()
                    .flex_1()
                    .min_w_0()
                    .aria_label("Ask AI"),
            )
            .child(
                Button::new("sql-ai-generate")
                    .small()
                    .primary()
                    .label("Generate")
                    .disabled(running)
                    .tooltip("Generate SQL from the prompt")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.start_ai(SqlAssistMode::Generate, cx);
                    })),
            )
            .child(
                Button::new("sql-ai-fix")
                    .small()
                    .ghost()
                    .label("Fix Error")
                    .disabled(!can_fix || running)
                    .tooltip("Fix the last failed query")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.start_ai(SqlAssistMode::FixError, cx);
                    })),
            )
            .child(
                Button::new("sql-ai-explain")
                    .small()
                    .ghost()
                    .label("Explain")
                    .disabled(running)
                    .tooltip("Explain the current SQL")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.start_ai(SqlAssistMode::Explain, cx);
                    })),
            )
            .child(
                Button::new("sql-ai-copilot")
                    .small()
                    .outline()
                    .label("Copilot")
                    .disabled(running)
                    .tooltip("Open AI Copilot with this editor context")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let focus = this.agent_focus(cx);
                        let prompt = {
                            let value = this.ai_prompt.read(cx).value().trim().to_string();
                            (!value.is_empty()).then_some(value)
                        };
                        cx.emit(SqlPanelEvent::OpenCopilot { focus, prompt });
                    })),
            )
            .when(running, |this| {
                this.child(
                    Button::new("sql-ai-cancel")
                        .small()
                        .ghost()
                        .label("Cancel")
                        .tooltip("Cancel the AI request")
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_ai(cx))),
                )
            })
            .child(
                Button::new("sql-ai-hide")
                    .ghost()
                    .xsmall()
                    .label("Hide")
                    .tooltip("Hide the AI assistant")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_ai_bar(cx))),
            )
            .into_any_element()
    }

    fn render_ai_card(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        if let Some(error) = self.ai_error.clone() {
            return Some(
                v_flex()
                    .id("sql-ai-card")
                    .debug_selector(|| "sql-ai-card".to_string())
                    .w_full()
                    .flex_shrink_0()
                    .gap_1()
                    .px_2()
                    .py_1p5()
                    .bg(theme.danger.opacity(0.06))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Icon::from(Lucide::Sparkles)
                                    .small()
                                    .text_color(theme.danger),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme.danger)
                                    .child("AI"),
                            )
                            .child(div().flex_1())
                            .child(
                                Button::new("sql-ai-dismiss")
                                    .ghost()
                                    .xsmall()
                                    .label("Dismiss")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dismiss_ai_card(cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.danger)
                            .child(error),
                    )
                    .into_any_element(),
            );
        }

        if let Some(response) = self.ai_response.clone() {
            let sql = response.sql.clone();
            let mut header = h_flex()
                .w_full()
                .items_center()
                .gap_1p5()
                .child(
                    Icon::from(Lucide::Sparkles)
                        .small()
                        .text_color(theme.primary),
                )
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.primary)
                        .child("AI"),
                );
            if let Some(sql) = sql.clone() {
                let insert_sql = sql.clone();
                let replace_sql = sql;
                header = header
                    .child(div().flex_1())
                    .child(
                        Button::new("sql-ai-insert")
                            .outline()
                            .xsmall()
                            .label("Insert SQL")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.insert_text(&insert_sql, window, cx);
                            })),
                    )
                    .child(
                        Button::new("sql-ai-replace")
                            .outline()
                            .xsmall()
                            .label("Replace Editor")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.replace_editor_sql(&replace_sql, window, cx);
                            })),
                    );
            } else {
                header = header.child(div().flex_1());
            }
            header = header.child(
                Button::new("sql-ai-dismiss")
                    .ghost()
                    .xsmall()
                    .label("Dismiss")
                    .on_click(cx.listener(|this, _, _, cx| this.dismiss_ai_card(cx))),
            );

            let mut card = v_flex()
                .id("sql-ai-card")
                .debug_selector(|| "sql-ai-card".to_string())
                .w_full()
                .flex_shrink_0()
                .gap_1()
                .px_2()
                .py_1p5()
                .max_h(px(170.))
                .overflow_hidden()
                .bg(theme.primary.opacity(0.05))
                .border_b_1()
                .border_color(theme.border)
                .child(header);
            if !response.explanation.trim().is_empty() {
                card = card.child(
                    div()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(response.explanation),
                );
            }
            if let Some(sql) = response.sql {
                card = card.child(
                    div()
                        .id("sql-ai-sql")
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.primary)
                        .child(sql),
                );
            }
            return Some(card.into_any_element());
        }

        if self.ai_running.is_some() {
            return Some(
                h_flex()
                    .id("sql-ai-card")
                    .debug_selector(|| "sql-ai-card".to_string())
                    .w_full()
                    .flex_shrink_0()
                    .gap_2()
                    .items_center()
                    .px_2()
                    .py_1p5()
                    .bg(theme.primary.opacity(0.05))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(Spinner::new().xsmall())
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Thinking…"),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("sql-ai-cancel-card")
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_ai(cx))),
                    )
                    .into_any_element(),
            );
        }
        None
    }

    fn render_results_pane(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let toolbar = self.render_result_toolbar(cx);
        let table = DataTable::new(self.table.state())
            .stripe(true)
            .bordered(false)
            .scrollbar_visible(true, true);
        fade_in(
            ("sql-result", self.result_seq),
            v_flex()
                .size_full()
                .min_h_0()
                .on_action(cx.listener(Self::on_copy_cell))
                // The macOS Edit menu sends the text input's copy action. Selected text wins, and
                // so does a focused input such as the WHERE box.
                .when(cfg!(target_os = "macos"), |pane| {
                    pane.on_action(cx.listener(|this, _: &input::Copy, window, cx| {
                        let text = gpui_kit::base::TextSelection::selected_text(window, cx);
                        let grid_focused = this.table.focus_handle(cx).is_focused(window);
                        if grid_focused && text.trim().is_empty() {
                            this.on_copy_cell(&CopyCell, window, cx);
                        } else {
                            cx.propagate();
                        }
                    }))
                })
                .on_action(cx.listener(Self::on_copy_row))
                .on_action(cx.listener(Self::on_start_cell_edit))
                .on_action(cx.listener(Self::on_set_cell_null))
                .on_action(cx.listener(Self::on_result_navigate_back))
                .on_action(cx.listener(Self::on_result_navigate_forward))
                .on_action(cx.listener(Self::on_preview_foreign_key_row))
                .child(toolbar)
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .min_w_0()
                        .key_context("SqlResultGrid")
                        .child(table),
                ),
        )
        .into_any_element()
    }

    fn render_result_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let active_results = self.result_tab == ResultTab::Results;
        let active_plan = self.result_tab == ResultTab::Plan;
        let active_info = self.result_tab == ResultTab::Info;
        let active_output = self.result_tab == ResultTab::Output;
        let active_result_id = self.active_result_tab_id;
        let output_count = self.output_log.len();
        let result_tabs: Vec<(u64, String, bool, String, usize, u64)> = self
            .result_tabs
            .iter()
            .map(|tab| {
                (
                    tab.id,
                    tab.title.clone(),
                    tab.pinned,
                    tab.view.sql.clone(),
                    tab.view.rows,
                    tab.view.duration_ms,
                )
            })
            .collect();
        let active_result_rows = if active_results {
            active_result_id.and_then(|id| {
                result_tabs
                    .iter()
                    .find(|(tab_id, ..)| *tab_id == id)
                    .map(|(_, _, _, _, rows, _)| *rows)
            })
        } else {
            None
        };

        let mut strip = h_flex()
            .id("sql-result-tabs")
            .debug_selector(|| "sql-result-tabs".to_string())
            .h(px(28.))
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .px_2()
            .bg(theme.secondary.opacity(0.35))
            .border_b_1()
            .border_color(theme.border);

        let mut output_tab = h_flex()
            .id("sql-result-tab-output")
            .test_support()
            .debug_selector(|| "sql-result-tab-output".to_string())
            .relative()
            .h(px(22.))
            .px_2()
            .items_center()
            .gap_1()
            .rounded(px(6.))
            .border_1()
            .border_color(theme.transparent)
            .cursor_pointer()
            .text_xs()
            .when(active_output, |this| {
                this.bg(theme.popover)
                    .border_color(theme.border)
                    .text_color(theme.foreground)
                    .font_medium()
            })
            .when(!active_output, |this| {
                this.text_color(theme.muted_foreground)
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.result_tab = ResultTab::Output;
                cx.notify();
            }))
            .child(
                Icon::from(Lucide::Terminal)
                    .xsmall()
                    .text_color(if active_output {
                        theme.foreground
                    } else {
                        theme.muted_foreground
                    }),
            )
            .child("Output")
            .when(output_count > 0, |this| {
                this.child(
                    div()
                        .h(px(15.))
                        .px(px(5.))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary.opacity(0.65))
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(10.))
                        .text_color(theme.muted_foreground)
                        .flex()
                        .items_center()
                        .child(output_count.to_string()),
                )
            });
        if active_output {
            output_tab = output_tab.child(active_tab_indicator(&theme));
        }
        strip = strip.child(output_tab);

        if result_tabs.is_empty() {
            let mut results_tab = h_flex()
                .id("sql-tab-results")
                .test_support()
                .debug_selector(|| "sql-tab-results".to_string())
                .relative()
                .h(px(22.))
                .px_2()
                .items_center()
                .rounded(px(6.))
                .border_1()
                .border_color(theme.transparent)
                .cursor_pointer()
                .text_xs()
                .when(active_results, |this| {
                    this.bg(theme.popover)
                        .border_color(theme.border)
                        .text_color(theme.foreground)
                        .font_medium()
                })
                .when(!active_results, |this| {
                    this.text_color(theme.muted_foreground)
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.result_tab = ResultTab::Results;
                    cx.notify();
                }))
                .child("Results");
            if active_results {
                results_tab = results_tab.child(active_tab_indicator(&theme));
            }
            strip = strip.child(results_tab);
        } else {
            for (id, title, pinned, sql, rows, duration_ms) in result_tabs {
                let active = active_results && active_result_id == Some(id);
                let normalized = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                let preview: String = normalized.chars().take(80).collect();
                let preview = if normalized.chars().count() > 80 {
                    format!("{preview}…")
                } else {
                    preview
                };
                let tooltip = if preview.is_empty() {
                    format!("{title}\n{rows} rows · {duration_ms} ms")
                } else {
                    format!("{title}\n{preview}\n{rows} rows · {duration_ms} ms")
                };
                let tab_button = Button::new(format!("sql-tab-result-{id}"))
                    .ghost()
                    .xsmall()
                    .compact()
                    .tab_stop(false)
                    .debug_selector(move || format!("sql-tab-result-{id}"))
                    .label(title.clone())
                    .text_xs()
                    .when(active, |this| {
                        this.text_color(theme.foreground).font_medium()
                    })
                    .when(!active, |this| this.text_color(theme.muted_foreground))
                    .tooltip(tooltip)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.activate_result_tab(id, cx);
                    }));
                let close_tooltip = format!("Close {title}");
                let close_button = Button::new(format!("sql-tab-result-close-{id}"))
                    .ghost()
                    .xsmall()
                    .compact()
                    .tab_stop(false)
                    .debug_selector(move || format!("sql-tab-result-close-{id}"))
                    .icon(
                        Icon::from(Lucide::Close)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    )
                    .accessibility_label(close_tooltip.clone())
                    .tooltip(close_tooltip)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_result_tab(id, cx);
                    }));
                let pin_tooltip = if pinned {
                    "Unpin tab"
                } else {
                    "Pin tab (keep across runs)"
                };
                let pin_button = Button::new(format!("sql-result-tab-pin-{id}"))
                    .ghost()
                    .xsmall()
                    .compact()
                    .tab_stop(false)
                    .debug_selector(move || format!("sql-result-tab-pin-{id}"))
                    .icon(Icon::from(Lucide::Pin).xsmall().text_color(if pinned {
                        theme.primary
                    } else {
                        theme.muted_foreground.opacity(0.45)
                    }))
                    .accessibility_label(pin_tooltip)
                    .tooltip(pin_tooltip)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(tab) = this.result_tabs.iter_mut().find(|tab| tab.id == id) {
                            tab.pinned = !tab.pinned;
                        }
                        cx.notify();
                    }));
                let mut tab_group = h_flex()
                    .id(format!("sql-tab-result-group-{id}"))
                    .relative()
                    .h(px(22.))
                    .items_center()
                    .gap_0p5()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme.transparent)
                    .child(tab_button)
                    .child(pin_button)
                    .child(close_button);
                if active {
                    tab_group = tab_group
                        .bg(theme.popover)
                        .border_color(theme.border)
                        .child(active_tab_indicator(&theme));
                }
                strip = strip.child(tab_group);
            }
        }

        if self.plan_view.is_some() {
            let close_plan = h_flex()
                .id("sql-tab-plan-close")
                .test_support()
                .debug_selector(|| "sql-tab-plan-close".to_string())
                .size(px(16.))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .rounded(theme.radius)
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    // Clicking the close button moves focus away from the plan tree, so treat an
                    // active Plan tab as having had focus for restoring the editor focus.
                    let plan_had_focus = this.result_tab == ResultTab::Plan
                        || this
                            .plan_view
                            .as_ref()
                            .is_some_and(|view| view.read(cx).has_focus(window, cx));
                    let was_active = this.result_tab == ResultTab::Plan;
                    this.plan_view = None;
                    if was_active {
                        this.result_tab = if this.info_view.is_some() {
                            ResultTab::Info
                        } else {
                            ResultTab::Results
                        };
                    }
                    if plan_had_focus {
                        this.focus_editor(window, cx);
                    }
                    cx.notify();
                }))
                .child(
                    Icon::from(Lucide::Close)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                );
            let mut plan_tab = h_flex()
                .id("sql-tab-plan")
                .test_support()
                .debug_selector(|| "sql-tab-plan".to_string())
                .relative()
                .h(px(22.))
                .px_2()
                .items_center()
                .gap_1()
                .rounded(px(6.))
                .border_1()
                .border_color(theme.transparent)
                .cursor_pointer()
                .text_xs()
                .when(active_plan, |this| {
                    this.bg(theme.popover)
                        .border_color(theme.border)
                        .text_color(theme.foreground)
                        .font_medium()
                })
                .when(!active_plan, |this| this.text_color(theme.muted_foreground))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.result_tab = ResultTab::Plan;
                    this.focus_plan_view(window, cx);
                    cx.notify();
                }))
                .child(Icon::from(Lucide::Activity).xsmall())
                .child("Plan")
                .child(close_plan);
            if active_plan {
                plan_tab = plan_tab.child(active_tab_indicator(&theme));
            }
            strip = strip.child(plan_tab).child(
                Button::new("sql-explain-slow-query-ai")
                    .ghost()
                    .xsmall()
                    .compact()
                    .icon(Icon::from(Lucide::Sparkles).xsmall())
                    .label("Explain Slow Query")
                    .tooltip("Ask Copilot to analyze this query plan")
                    .debug_selector(|| "sql-explain-slow-query-ai".to_string())
                    .on_click(cx.listener(|this, _, _, cx| {
                        let focus = this.agent_focus(cx);
                        cx.emit(SqlPanelEvent::OpenCopilot {
                            focus,
                            prompt: Some(
                                "Analyze this SQL query and its execution plan for bottlenecks and suggest concrete index or query optimizations.".to_string(),
                            ),
                        });
                    })),
            );
        }

        if self.info_view.is_some() {
            let close_info = h_flex()
                .id("sql-tab-info-close")
                .test_support()
                .debug_selector(|| "sql-tab-info-close".to_string())
                .size(px(16.))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .rounded(theme.radius)
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.close_info_tab(window, cx);
                }))
                .child(
                    Icon::from(Lucide::Close)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                );
            let mut info_tab = h_flex()
                .id("sql-tab-info")
                .test_support()
                .debug_selector(|| "sql-tab-info".to_string())
                .relative()
                .h(px(22.))
                .px_2()
                .items_center()
                .gap_1()
                .rounded(px(6.))
                .border_1()
                .border_color(theme.transparent)
                .cursor_pointer()
                .text_xs()
                .when(active_info, |this| {
                    this.bg(theme.popover)
                        .border_color(theme.border)
                        .text_color(theme.foreground)
                        .font_medium()
                })
                .when(!active_info, |this| this.text_color(theme.muted_foreground))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.result_tab = ResultTab::Info;
                    this.focus_editor(window, cx);
                    cx.notify();
                }))
                .child(Icon::from(Lucide::Info).xsmall())
                .child("Info")
                .child(close_info);
            if active_info {
                info_tab = info_tab.child(active_tab_indicator(&theme));
            }
            strip = strip.child(info_tab);
        }

        if let Some(rows) = active_result_rows {
            let row_label = if rows == 1 {
                "1 row".to_string()
            } else {
                format!("{rows} rows")
            };
            strip = strip.child(div().flex_1()).child(
                div()
                    .id("sql-result-row-count")
                    .test_support()
                    .debug_selector(|| "sql-result-row-count".to_string())
                    .flex_shrink_0()
                    .h(px(18.))
                    .px(px(7.))
                    .rounded_full()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.55))
                    .flex()
                    .items_center()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(10.))
                    .text_color(theme.muted_foreground)
                    .child(row_label),
            );
        }

        strip.into_any_element()
    }

    /// Renders the DataGrip-style console execution log shown by the `Output` tab.
    fn render_output_pane(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let count = self.output_log.len();
        let clear_disabled = count == 0;
        let header = h_flex()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Icon::from(Lucide::Terminal)
                    .xsmall()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .text_xs()
                    .font_medium()
                    .text_color(theme.foreground)
                    .child("Console Output"),
            )
            .when(count > 0, |this| {
                this.child(
                    div()
                        .px(px(4.))
                        .rounded(theme.radius)
                        .bg(theme.secondary.opacity(0.8))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(count.to_string()),
                )
            })
            .child(div().flex_1())
            .child(
                Button::new("sql-output-clear")
                    .ghost()
                    .xsmall()
                    .compact()
                    .debug_selector(|| "sql-output-clear".to_string())
                    .label("Clear")
                    .tooltip("Clear console output")
                    .accessibility_label("Clear console output")
                    .disabled(clear_disabled)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.output_log.clear();
                        cx.notify();
                    })),
            );

        let mut log_list = v_flex()
            .id("sql-output-log")
            .debug_selector(|| "sql-output-log".to_string())
            .w_full()
            .min_w_0()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .font_family(theme.mono_font_family.clone());

        if self.output_log.is_empty() {
            log_list = log_list.child(
                div()
                    .p_3()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("No queries executed yet."),
            );
        } else {
            for entry in &self.output_log {
                let normalized = entry.sql.split_whitespace().collect::<Vec<_>>().join(" ");
                let preview: String = normalized.chars().take(120).collect();
                let preview = if normalized.chars().count() > 120 {
                    format!("{preview}…")
                } else {
                    preview
                };
                let (glyph, glyph_color) = match &entry.status {
                    OutputLogStatus::Success { .. } => ("✓", theme.success),
                    OutputLogStatus::Error(_) => ("✗", theme.danger),
                    OutputLogStatus::Cancelled => ("⊘", theme.muted_foreground),
                };
                let (summary, summary_color) = match &entry.status {
                    OutputLogStatus::Success {
                        rows,
                        rows_affected,
                        has_columns,
                        duration_ms,
                    } => (
                        format_output_success_summary(
                            &entry.sql,
                            *rows,
                            *rows_affected,
                            *has_columns,
                            *duration_ms,
                        ),
                        theme.muted_foreground,
                    ),
                    OutputLogStatus::Error(message) => (message.clone(), theme.danger),
                    OutputLogStatus::Cancelled => ("Cancelled".to_string(), theme.muted_foreground),
                };
                let entry_id = entry.id;
                let row = h_flex()
                    .id(format!("sql-output-entry-{entry_id}"))
                    .debug_selector(move || format!("sql-output-entry-{entry_id}"))
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.5))
                    .text_xs()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(theme.muted_foreground)
                            .child(entry.timestamp.clone()),
                    )
                    .child(div().flex_shrink_0().text_color(glyph_color).child(glyph))
                    .when_some(entry.database.clone(), |this, database| {
                        this.child(Tag::secondary().small().child(database))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.foreground)
                            .child(preview),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(summary_color)
                            .child(summary),
                    );
                log_list = log_list.child(row);
            }
        }

        v_flex()
            .id("sql-output-pane")
            .debug_selector(|| "sql-output-pane".to_string())
            .size_full()
            .min_h_0()
            .w_full()
            .min_w_0()
            .bg(theme.background)
            .child(header)
            .child(log_list)
            .into_any_element()
    }

    fn render_result(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.result_tabs.is_empty()
            && self.output_log.is_empty()
            && self.plan_view.is_none()
            && self.info_view.is_none()
        {
            return self.render_results_pane(cx);
        }
        let tab_strip = self.render_result_tabs(cx);
        let plan_view = self.plan_view.clone();
        let info_view = self.info_view.clone();
        let content: AnyElement = match self.result_tab {
            ResultTab::Results => self.render_results_pane(cx),
            ResultTab::Output => self.render_output_pane(cx),
            ResultTab::Plan => match plan_view {
                Some(plan_view) => div()
                    .size_full()
                    .min_h_0()
                    .w_full()
                    .min_w_0()
                    .key_context("PlanViewPane")
                    .child(plan_view)
                    .into_any_element(),
                None => self.render_results_pane(cx),
            },
            ResultTab::Info => match info_view {
                Some(info_view) => div()
                    .size_full()
                    .min_h_0()
                    .w_full()
                    .min_w_0()
                    .key_context("ObjectInfoPane")
                    .child(info_view)
                    .into_any_element(),
                None => self.render_results_pane(cx),
            },
        };
        v_flex()
            .size_full()
            .min_h_0()
            .w_full()
            .min_w_0()
            .child(tab_strip)
            .child(div().flex_1().min_h_0().w_full().min_w_0().child(content))
            .into_any_element()
    }

    fn on_copy_cell(&mut self, _: &CopyCell, window: &mut Window, cx: &mut Context<Self>) {
        self.table.commit_active_editor(window, cx);
        self.copy_selection_to_clipboard(cx);
    }

    fn on_copy_row(&mut self, _: &CopyRow, window: &mut Window, cx: &mut Context<Self>) {
        self.table.commit_active_editor(window, cx);
        if self.table.copy_selected_row(cx).is_some() {
            self.report_message(StatusMessage::success("Copied row to clipboard"), cx);
        }
    }

    fn render_editor_content(&mut self, cx: &mut Context<Self>) -> Div {
        let mut editor_content = v_flex().size_full().min_h_0().min_w_0();
        if self.ai_bar_open {
            editor_content = editor_content.child(self.render_ai_bar(cx));
        }
        if let Some(card) = self.render_ai_card(cx) {
            editor_content = editor_content.child(card);
        }
        editor_content.child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(self.render_editor(cx)),
        )
    }

    fn render_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let editor_content = self.render_editor_content(cx);
        if self.external_result_pane {
            return div()
                .id("sql-body")
                .debug_selector(|| "sql-body".to_string())
                .size_full()
                .min_h_0()
                .min_w_0()
                .overflow_hidden()
                .bg(theme.background)
                .child(editor_content)
                .into_any_element();
        }
        let editor_pane = resizable_panel()
            .size_range(MIN_SPLIT_PANE_HEIGHT..Pixels::MAX)
            .child(
                div().size_full().pb(islands::HALF_GAP).child(
                    div()
                        .id("sql-editor-pane")
                        .test_support()
                        .debug_selector(|| "sql-editor-pane".to_string())
                        .size_full()
                        .min_h_0()
                        .min_w_0()
                        .bg(theme.background)
                        .border_b_1()
                        .border_color(theme.window_border)
                        .child(editor_content),
                ),
            );
        let result_content = div()
            .size_full()
            .min_h_0()
            .w_full()
            .min_w_0()
            .child(self.render_result(cx));
        let result_pane = resizable_panel()
            .size(DEFAULT_RESULT_HEIGHT)
            .size_range(MIN_SPLIT_PANE_HEIGHT..Pixels::MAX)
            .child(
                div().size_full().pt(islands::HALF_GAP).child(
                    div()
                        .id("sql-result-pane")
                        .test_support()
                        .debug_selector(|| "sql-result-pane".to_string())
                        .size_full()
                        .min_h_0()
                        .w_full()
                        .min_w_0()
                        .bg(theme.background)
                        .border_t_1()
                        .border_color(theme.window_border)
                        .child(result_content),
                ),
            );

        div()
            .id("sql-body")
            .debug_selector(|| "sql-body".to_string())
            .size_full()
            .p_0()
            .bg(islands::canvas(cx))
            .child(
                v_resizable("sql-panel-result-split")
                    .with_state(&self.split_state)
                    .with_handle_appearance(islands::gutter_handle())
                    .child(editor_pane)
                    .child(result_pane),
            )
            .into_any_element()
    }

    /// Renders only the result pane and status strip for the workspace's sibling result island.
    ///
    /// Carries the `SqlPanel` key context and action handlers so shortcuts such as `Ctrl+Enter`
    /// continue to work while focus is inside the result table.
    pub fn render_external_result_pane(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let result = self.render_result(cx);
        let status = self.render_status(cx);
        v_flex()
            .id("sql-result-pane")
            .test_support()
            .debug_selector(|| "sql-result-pane".to_string())
            .key_context("SqlPanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &RunQuery, window, cx| this.run_query(window, cx)))
            .on_action(cx.listener(Self::on_cancel_query))
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(div().flex_1().min_h_0().w_full().min_w_0().child(result))
            .child(status)
            .into_any_element()
    }

    fn render_connection_banner(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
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
            ConnectionStatus::Failed(message) => {
                let banner = h_flex()
                    .gap_3()
                    .items_start()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .flex_shrink_0()
                    .bg(theme.danger.opacity(0.1))
                    .border_b_1()
                    .border_color(theme.danger)
                    .child(
                        Icon::from(IconName::TriangleAlert)
                            .small()
                            .flex_shrink_0()
                            .text_color(theme.danger),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(theme.danger)
                            .child(message),
                    )
                    .child(
                        Button::new("sql-retry")
                            .small()
                            .icon(IconName::RefreshCw)
                            .label("Retry")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.ensure_active_database(cx);
                            })),
                    );
                Some(fade_slide_in(("sql-banner", self.banner_seq), banner).into_any_element())
            }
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
                            .child(match self.active_database.as_deref() {
                                Some(database) => {
                                    format!("Connecting to {} · {database}…", self.profile.name)
                                }
                                None => format!("Connecting to {}…", self.profile.name),
                            }),
                    )
                    .into_any_element(),
            ),
            ConnectionStatus::Idle | ConnectionStatus::Ready => None,
        }
    }

    fn render_status(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let mut strip = h_flex()
            .gap_2()
            .items_center()
            .px_2()
            .py_1()
            .min_h(px(28.))
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .overflow_hidden()
            .bg(theme.secondary.opacity(0.5))
            .border_t_1()
            .border_color(theme.border)
            .text_xs();

        match &self.status {
            RunStatus::Idle => {
                let (text, color, dot) = if self.missing {
                    ("Connection deleted", theme.danger, theme.danger)
                } else {
                    match self.session_status(cx) {
                        ConnectionStatus::Idle => (
                            "Not connected",
                            theme.muted_foreground,
                            theme.muted_foreground,
                        ),
                        ConnectionStatus::Connecting => (
                            "Connecting…",
                            theme.muted_foreground,
                            theme.muted_foreground,
                        ),
                        ConnectionStatus::Ready => ("Ready", theme.muted_foreground, theme.success),
                        ConnectionStatus::Failed(_) => {
                            ("Not connected", theme.danger, theme.danger)
                        }
                    }
                };
                strip = strip
                    .child(status_dot(dot))
                    .child(div().text_color(color).child(text));
            }
            RunStatus::Running { started } => {
                strip = strip
                    .child(pulse_dot("sql-running-dot", theme.primary))
                    .child(Spinner::new().xsmall())
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child(format!("Running… {:.1}s", started.elapsed().as_secs_f32())),
                    );
            }
            RunStatus::Done {
                elapsed_ms,
                rows,
                truncated,
                rows_affected,
            } => {
                strip = strip.child(status_dot(theme.success));
                let text = match rows_affected {
                    Some(affected) => format!("{affected} rows affected · {elapsed_ms} ms"),
                    None => format!("{rows} rows · {elapsed_ms} ms"),
                };
                strip = strip.child(div().text_color(theme.muted_foreground).child(text));
                if *truncated {
                    strip = strip.child(Tag::warning().small().child("Row limit reached"));
                }
            }
            RunStatus::Explained { mode, elapsed_ms } => {
                let (label, color) = match mode {
                    ExplainMode::Estimated => ("Estimated plan", theme.primary),
                    ExplainMode::Actual => ("Actual plan", theme.success),
                };
                strip = strip.child(status_dot(color)).child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child(format!("{label} · {elapsed_ms} ms")),
                );
            }
            RunStatus::Cancelled => {
                strip = strip
                    .child(status_dot(theme.muted_foreground))
                    .child(div().text_color(theme.muted_foreground).child("Cancelled"));
            }
            RunStatus::Error(message) => {
                let error = h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .items_start()
                    .child(status_dot(theme.danger))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(theme.danger)
                            .child(message.clone()),
                    )
                    .child(
                        Button::new("sql-dismiss-error")
                            .ghost()
                            .xsmall()
                            .label("Dismiss")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.status = RunStatus::Idle;
                                this.profiles
                                    .update(cx, |model, cx| model.clear_error_status(cx));
                                cx.notify();
                            })),
                    );
                strip = strip.child(fade_in(("sql-err", self.error_seq), error));
            }
        }

        if let Some(notice) = &self.notice {
            let color = if notice.is_error {
                theme.danger
            } else {
                theme.muted_foreground
            };
            strip = strip.child(fade_in(
                ("sql-notice", self.notice_seq),
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(div().min_w_0().text_color(color).child(notice.text.clone())),
            ));
        }

        let mut hints = h_flex().gap_1p5().items_center().flex_shrink_0();
        for (key, label) in [
            (SharedString::from("Tab"), "snippet"),
            (shortcuts::label(shortcuts::SHOW_COMPLETIONS), "complete"),
            (shortcuts::label(shortcuts::RUN_QUERY), "run"),
        ] {
            hints = hints.child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(Kbd::label(key))
                    .child(div().text_color(theme.muted_foreground).child(label)),
            );
        }
        if self.read_only_session {
            hints = hints.child(Tag::danger().small().child("READ-ONLY"));
        }

        strip = strip.child(div().flex_1()).child(hints);
        strip.into_any_element()
    }
}

impl Focusable for SqlPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<SqlPanelEvent> for SqlPanel {}
impl EventEmitter<PanelEvent> for SqlPanel {}

impl Drop for SqlPanel {
    fn drop(&mut self) {
        if let Some((token, task)) = self.running.take() {
            token.cancel();
            drop(task);
        }
        if let Some((token, task)) = self.ai_running.take() {
            token.cancel();
            drop(task);
        }
    }
}

impl BasePanel for SqlPanel {
    fn panel_name(&self) -> &'static str {
        "SqlPanel"
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active {
            if self.needs_connect {
                self.needs_connect = false;
                self.connect(window, cx);
            }
            cx.emit(SqlPanelEvent::Activated);
        }
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.stop_query();
        self.console_sessions.clear();
        self.set_all_tables_query_running(false, cx);
        self.stop_ai();
        // Only the lease goes away: the session stays open for the explorer and for any other
        // console of the same connection.
        let id = self.profile.id;
        self.connections
            .update(cx, |manager, _| manager.release_lease(id));
        cx.emit(SqlPanelEvent::Closed(id));
    }
}

impl DockPanel for SqlPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(SharedString::from(self.console_title()))
    }

    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let title = self.console_title();
        let prod = self.profile.environment == Environment::Prod;
        h_flex()
            .gap_2()
            .items_center()
            .min_w_0()
            .child(service_brand_icon(self.profile.kind, px(16.)))
            .when(prod, |this| {
                this.child(
                    div()
                        .size(px(8.))
                        .rounded_full()
                        .bg(theme.danger)
                        .flex_shrink_0(),
                )
            })
            .when_some(self.profile.color, |this, color| {
                this.child(connection_color::swatch(color, theme.is_dark()))
            })
            .child(div().min_w_0().truncate().child(title))
    }

    fn title_style(&self, cx: &App) -> Option<TitleStyle> {
        let theme = cx.theme();
        (self.profile.environment == Environment::Prod).then_some(TitleStyle {
            background: theme.danger,
            foreground: theme.danger_foreground,
        })
    }
}

/// Wrapper view mounting a [`SqlPanel`]'s result pane and status strip in the workspace's
/// separate result island. Observes the panel so every notification repaints the island.
pub struct SqlResultIslandView {
    panel: Entity<SqlPanel>,
    _panel_observation: Subscription,
}

impl SqlResultIslandView {
    /// Creates a result island view bound to `panel`.
    pub fn new(panel: Entity<SqlPanel>, cx: &mut Context<Self>) -> Self {
        let panel_observation = cx.observe(&panel, |_, _, cx| cx.notify());
        Self {
            panel,
            _panel_observation: panel_observation,
        }
    }
}

impl Render for SqlResultIslandView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.panel
            .update(cx, |panel, cx| panel.render_external_result_pane(cx))
    }
}

impl Render for SqlPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        // Theme switches refresh windows without notifying this panel; refresh the frame color
        // after rendering so the decoration follows the active theme.
        if self
            .last_execution_frame
            .as_ref()
            .is_some_and(|(_, color)| *color != theme.success)
        {
            let panel = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = panel.update(cx, |this, cx| this.sync_execution_frame(cx));
            });
        }
        let prod = self.profile.environment == Environment::Prod;
        let accent = env_style::accent_color(self.profile.environment, cx);
        let banner = env_style::read_only_banner(self.profile.environment, self.read_only_session);
        let warning =
            env_style::environment_warning(self.profile.environment, self.read_only_session);

        let toolbar = self.render_toolbar(cx);
        let body = self.render_body(cx);
        let connection_banner = self.render_connection_banner(cx);
        let status = (!self.external_result_pane).then(|| self.render_status(cx));

        v_flex()
            .id("sql-panel")
            .debug_selector(|| "sql-panel".to_string())
            .key_context("SqlPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .when(prod, |this| this.border_t_4().border_color(accent))
            .when_some(
                connection_color::accent_bar(self.profile.color, theme.is_dark()),
                |this, bar| this.child(bar),
            )
            .on_action(cx.listener(|this, _: &RunQuery, window, cx| this.run_query(window, cx)))
            .on_action(cx.listener(Self::on_cancel_query))
            .when(prod, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .w_full()
                        .min_w_0()
                        .px_3()
                        .py_2()
                        .flex_shrink_0()
                        .bg(accent.opacity(0.12))
                        .border_b_1()
                        .border_color(accent)
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .font_semibold()
                                .text_color(accent)
                                .child(banner.unwrap_or("PRODUCTION")),
                        )
                        .when_some(warning, |this, warning| {
                            this.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(warning),
                            )
                        }),
                )
            })
            .child(toolbar)
            .when_some(connection_banner, |this, banner| this.child(banner))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(body),
            )
            .when_some(status, |this, status| this.child(status))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::component::dock::BasePanel as _;
    use gpui_kit::component::input::EditorState;
    use gpui_kit::component::table::TableSelection;
    use gpui_kit::prelude::*;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{
        Context, ElementId, Entity, Focusable as _, IntoElement, Render, ScrollDelta, Task,
        TestAppContext, VisualTestContext, Window, div, point, px,
    };
    use kestrel_core::{
        AgentFocus, AuthMethod, CancellationToken, CellValue, ColumnMeta, ConnectionProfile,
        ConnectionProvider, CoreError, CoreResult, Dialect, EditBatch, EditColumn, EditOutcome,
        EditTarget, EditValue, Editability, Environment, ExecutionPlan, ExplainMode,
        ExplainRequest, ForeignKey, InMemoryProfileStore, InMemorySecretStore, ObjectColumn,
        ObjectDetails, ObjectIndex, ProfileService, ProviderFactory, ProviderRegistry,
        QueryRequest, SecretKey, SecretStore, ServiceKind, SqlAssistMode, SqlProvider, TableRef,
        TabularResult, ValueClass,
    };

    use super::{
        ExportFormat, FkAction, OutputLogStatus, ProfilesModel, QueryExecutionMode, ResultTab,
        RunStatus, SqlPanel, SqlPanelEvent, fk_source_name, format_page_size,
        parse_single_table_query, write_export,
    };
    use crate::connections::{CatalogScope, ConnectionManager, ConnectionStatus, TableKey};
    use crate::panels::object_info_view::ObjectInfoState;
    use crate::runtime::TokioRuntime;
    use crate::session::{OpenedTableSource, SavedTab};
    use crate::shortcuts;
    use crate::state::AppServices;
    use crate::test_support::TestAiAssistant;

    const BASE_SESSION_ID: u64 = 0;

    /// One statement executed by the fake provider.
    #[derive(Clone)]
    struct ExecutedStatement {
        database: Option<String>,
        sql: String,
        max_rows: Option<usize>,
        resolve_edit_target: bool,
        read_only: bool,
        cancel: Option<CancellationToken>,
        session_id: u64,
    }

    #[derive(Clone)]
    struct AppliedBatch {
        database: Option<String>,
        batch: EditBatch,
    }

    #[derive(Clone, Default)]
    enum EditBehaviour {
        #[default]
        Echo,
        Readback(Vec<Vec<CellValue>>),
        Conflict {
            row: usize,
            matched: u64,
        },
        CommitUnknown,
        Error(String),
    }

    #[derive(Clone)]
    struct ExplainedRequest {
        database: Option<String>,
        sql: String,
        mode: ExplainMode,
        read_only: bool,
        cancel: Option<CancellationToken>,
    }

    #[derive(Clone)]
    enum ExplainBehaviour {
        Plan(ExecutionPlan),
        Error(String),
        WaitForCancel,
    }

    impl Default for ExplainBehaviour {
        fn default() -> Self {
            Self::Plan(sample_plan(ExplainMode::Estimated))
        }
    }

    #[derive(Clone)]
    struct DescribedRequest {
        name: String,
    }

    #[derive(Clone)]
    enum DescribeResponse {
        Details(ObjectDetails),
        Error(String),
        Wait(Arc<tokio::sync::Notify>, ObjectDetails),
    }

    /// Statements and edits handled by the fake provider.
    #[derive(Default)]
    struct Executed {
        statements: std::sync::Mutex<Vec<ExecutedStatement>>,
        applied: std::sync::Mutex<Vec<AppliedBatch>>,
        edit_behaviour: std::sync::Mutex<EditBehaviour>,
        query_result: std::sync::Mutex<Option<TabularResult>>,
        query_results_by_sql: std::sync::Mutex<std::collections::HashMap<String, TabularResult>>,
        query_errors_by_sql: std::sync::Mutex<std::collections::HashMap<String, String>>,
        explained: std::sync::Mutex<Vec<ExplainedRequest>>,
        explain_behaviour: std::sync::Mutex<ExplainBehaviour>,
        described: std::sync::Mutex<Vec<DescribedRequest>>,
        describe_responses: std::sync::Mutex<Vec<(String, DescribeResponse)>>,
        describe_completions: AtomicUsize,
        wait_for_cancel: AtomicBool,
        next_session_id: AtomicUsize,
        dropped_sessions: std::sync::Mutex<Vec<u64>>,
        sessions_disabled: AtomicBool,
    }

    impl Executed {
        fn allocate_session_id(&self) -> u64 {
            self.next_session_id.fetch_add(1, Ordering::SeqCst) as u64 + 1
        }

        fn record_session_drop(&self, session_id: u64) {
            self.dropped_sessions
                .lock()
                .expect("dropped sessions lock")
                .push(session_id);
        }

        fn dropped_sessions(&self) -> Vec<u64> {
            self.dropped_sessions
                .lock()
                .expect("dropped sessions lock")
                .clone()
        }

        fn set_sessions_enabled(&self, enabled: bool) {
            self.sessions_disabled.store(!enabled, Ordering::SeqCst);
        }

        fn sessions_enabled(&self) -> bool {
            !self.sessions_disabled.load(Ordering::SeqCst)
        }

        fn set_wait_for_cancel(&self, wait: bool) {
            self.wait_for_cancel.store(wait, Ordering::SeqCst);
        }

        fn wait_for_cancel(&self) -> bool {
            self.wait_for_cancel.load(Ordering::SeqCst)
        }

        fn record(&self, profile: &ConnectionProfile, session_id: u64, request: &QueryRequest) {
            self.statements
                .lock()
                .expect("executed lock")
                .push(ExecutedStatement {
                    database: profile.database.clone(),
                    sql: request.sql.clone(),
                    max_rows: request.max_rows,
                    resolve_edit_target: request.resolve_edit_target,
                    read_only: request.read_only,
                    cancel: request.cancel.clone(),
                    session_id,
                });
        }

        fn statements(&self) -> Vec<ExecutedStatement> {
            self.statements.lock().expect("executed lock").clone()
        }

        fn record_edit(&self, profile: &ConnectionProfile, batch: &EditBatch) {
            self.applied
                .lock()
                .expect("applied lock")
                .push(AppliedBatch {
                    database: profile.database.clone(),
                    batch: batch.clone(),
                });
        }

        fn applied(&self) -> Vec<AppliedBatch> {
            self.applied.lock().expect("applied lock").clone()
        }

        fn set_edit_behaviour(&self, behaviour: EditBehaviour) {
            *self.edit_behaviour.lock().expect("edit behaviour lock") = behaviour;
        }

        fn edit_behaviour(&self) -> EditBehaviour {
            self.edit_behaviour
                .lock()
                .expect("edit behaviour lock")
                .clone()
        }

        fn set_query_result(&self, result: TabularResult) {
            *self.query_result.lock().expect("query result lock") = Some(result);
        }

        fn query_result(&self) -> Option<TabularResult> {
            self.query_result.lock().expect("query result lock").clone()
        }

        fn set_query_result_for_sql(&self, sql: &str, result: TabularResult) {
            self.query_results_by_sql
                .lock()
                .expect("query results lock")
                .insert(sql.to_string(), result);
        }

        fn query_result_for_sql(&self, sql: &str) -> Option<TabularResult> {
            self.query_results_by_sql
                .lock()
                .expect("query results lock")
                .get(sql)
                .cloned()
        }

        fn set_query_error_for_sql(&self, sql: &str, message: &str) {
            self.query_errors_by_sql
                .lock()
                .expect("query errors lock")
                .insert(sql.to_string(), message.to_string());
        }

        fn query_error_for_sql(&self, sql: &str) -> Option<String> {
            self.query_errors_by_sql
                .lock()
                .expect("query errors lock")
                .get(sql)
                .cloned()
        }

        fn record_explain(&self, profile: &ConnectionProfile, request: &ExplainRequest) {
            self.explained
                .lock()
                .expect("explained lock")
                .push(ExplainedRequest {
                    database: profile.database.clone(),
                    sql: request.sql.clone(),
                    mode: request.mode,
                    read_only: request.read_only,
                    cancel: request.cancel.clone(),
                });
        }

        fn explained(&self) -> Vec<ExplainedRequest> {
            self.explained.lock().expect("explained lock").clone()
        }

        fn set_explain_behaviour(&self, behaviour: ExplainBehaviour) {
            *self
                .explain_behaviour
                .lock()
                .expect("explain behaviour lock") = behaviour;
        }

        fn explain_behaviour(&self) -> ExplainBehaviour {
            self.explain_behaviour
                .lock()
                .expect("explain behaviour lock")
                .clone()
        }

        fn record_describe(&self, name: &str) {
            self.described
                .lock()
                .expect("described lock")
                .push(DescribedRequest {
                    name: name.to_string(),
                });
        }

        fn described(&self) -> Vec<DescribedRequest> {
            self.described.lock().expect("described lock").clone()
        }

        fn set_describe_response(&self, name: &str, response: DescribeResponse) {
            let mut responses = self
                .describe_responses
                .lock()
                .expect("describe responses lock");
            responses.retain(|(key, _)| key != name);
            responses.push((name.to_string(), response));
        }

        fn describe_response(&self, name: &str) -> Option<DescribeResponse> {
            self.describe_responses
                .lock()
                .expect("describe responses lock")
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, response)| response.clone())
        }

        fn describe_completions(&self) -> usize {
            self.describe_completions.load(Ordering::SeqCst)
        }
    }

    fn sample_object_details_for(schema: &str, name: &str) -> ObjectDetails {
        ObjectDetails {
            schema: schema.to_string(),
            name: name.to_string(),
            kind: "table".to_string(),
            columns: vec![
                ObjectColumn {
                    name: "ID".to_string(),
                    sql_type: "int".to_string(),
                    nullable: false,
                    default: None,
                    identity: true,
                    is_pk: true,
                },
                ObjectColumn {
                    name: "ORG_ID".to_string(),
                    sql_type: "int".to_string(),
                    nullable: false,
                    default: Some("((0))".to_string()),
                    identity: false,
                    is_pk: false,
                },
                ObjectColumn {
                    name: "NOTE".to_string(),
                    sql_type: "nvarchar(50)".to_string(),
                    nullable: true,
                    default: None,
                    identity: false,
                    is_pk: false,
                },
            ],
            indexes: vec![ObjectIndex {
                name: "PK_OBOP_ORDER".to_string(),
                unique: true,
                primary: true,
                columns: vec!["ID".to_string()],
                included: vec!["ORG_ID".to_string()],
            }],
            foreign_keys: vec![ForeignKey {
                name: "FK_OBOP_ORDER_ORG".to_string(),
                schema: "dbo".to_string(),
                table: "OBOP_ORDER".to_string(),
                columns: vec!["ORG_ID".to_string()],
                ref_schema: "dbo".to_string(),
                ref_table: "ORG".to_string(),
                ref_columns: vec!["ID".to_string()],
            }],
            referenced_by: vec![ForeignKey {
                name: "FK_OBOP_LINE_ORDER".to_string(),
                schema: "dbo".to_string(),
                table: "OBOP_LINE".to_string(),
                columns: vec!["ORDER_ID".to_string()],
                ref_schema: "dbo".to_string(),
                ref_table: "OBOP_ORDER".to_string(),
                ref_columns: vec!["ID".to_string()],
            }],
            row_estimate: Some(12_345),
            triggers: Vec::new(),
        }
    }

    fn sample_object_details() -> ObjectDetails {
        sample_object_details_for("dbo", "OBOP_ORDER")
    }

    fn sample_plan(mode: ExplainMode) -> ExecutionPlan {
        let json = r#"[{"Plan":{"Node Type":"Seq Scan","Relation Name":"orders","Startup Cost":0.0,"Total Cost":120.0,"Plan Rows":100,"Actual Rows":10,"Actual Loops":1,"Actual Total Time":4.0}}]"#;
        let mut plan = kestrel_core::parse_postgres_plan(json).expect("sample plan parses");
        plan.mode = mode;
        plan
    }

    /// Minimal SQL provider used only to reach the connected layout in the overlap test.
    struct LayoutSqlProvider {
        profile: ConnectionProfile,
        executed: Arc<Executed>,
        session_id: u64,
    }

    impl Drop for LayoutSqlProvider {
        fn drop(&mut self) {
            if self.session_id != BASE_SESSION_ID {
                self.executed.record_session_drop(self.session_id);
            }
        }
    }

    #[async_trait]
    impl ConnectionProvider for LayoutSqlProvider {
        fn id(&self) -> uuid::Uuid {
            self.profile.id
        }

        fn kind(&self) -> ServiceKind {
            self.profile.kind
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

        fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl SqlProvider for LayoutSqlProvider {
        fn open_session(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
            if !self.executed.sessions_enabled() {
                return None;
            }
            Some(Arc::new(Self {
                profile: self.profile.clone(),
                executed: self.executed.clone(),
                session_id: self.executed.allocate_session_id(),
            }))
        }

        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["postgres".to_string(), "score_rp".to_string()])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            Ok(vec![
                TableRef {
                    schema: Some("public".to_string()),
                    name: "characters".to_string(),
                    kind: "table".to_string(),
                    row_estimate: None,
                },
                TableRef {
                    schema: Some("dbo".to_string()),
                    name: "OBOP_ORDER".to_string(),
                    kind: "table".to_string(),
                    row_estimate: None,
                },
                TableRef {
                    schema: Some("dbo".to_string()),
                    name: "IDMA_AUTH_HISTORY".to_string(),
                    kind: "table".to_string(),
                    row_estimate: None,
                },
            ])
        }

        async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
            if table.name.eq_ignore_ascii_case("OBOP_ORDER") {
                return Ok(vec![
                    ColumnMeta {
                        name: "ID".to_string(),
                        type_name: Some("int".to_string()),
                        nullable: Some(false),
                    },
                    ColumnMeta {
                        name: "ORDER_NUM".to_string(),
                        type_name: Some("varchar".to_string()),
                        nullable: Some(true),
                    },
                    ColumnMeta {
                        name: "STATUS".to_string(),
                        type_name: Some("varchar".to_string()),
                        nullable: Some(true),
                    },
                ]);
            }
            Ok(Vec::new())
        }

        async fn execute(&self, request: QueryRequest) -> CoreResult<TabularResult> {
            self.executed
                .record(&self.profile, self.session_id, &request);
            if self.executed.wait_for_cancel() {
                if let Some(token) = &request.cancel {
                    token.cancelled().await;
                }
                return Err(CoreError::Cancelled);
            }
            if let Some(message) = self.executed.query_error_for_sql(&request.sql) {
                return Err(CoreError::Query(message));
            }
            if let Some(result) = self.executed.query_result_for_sql(&request.sql) {
                return Ok(result);
            }
            if let Some(result) = self.executed.query_result() {
                return Ok(result);
            }
            Ok(TabularResult::new(
                vec![ColumnMeta::new("id")],
                vec![vec![CellValue::Int(1)]],
            ))
        }

        async fn describe_object(&self, name: &str) -> CoreResult<ObjectDetails> {
            self.executed.record_describe(name);
            let response = self
                .executed
                .describe_response(name)
                .unwrap_or_else(|| DescribeResponse::Details(sample_object_details()));
            let outcome = match response {
                DescribeResponse::Details(details) => Ok(details),
                DescribeResponse::Error(message) => Err(CoreError::Query(message)),
                DescribeResponse::Wait(release, details) => {
                    release.notified().await;
                    Ok(details)
                }
            };
            self.executed
                .describe_completions
                .fetch_add(1, Ordering::SeqCst);
            outcome
        }

        async fn explain(&self, request: ExplainRequest) -> CoreResult<ExecutionPlan> {
            self.executed.record_explain(&self.profile, &request);
            match self.executed.explain_behaviour() {
                ExplainBehaviour::Plan(plan) => Ok(plan),
                ExplainBehaviour::Error(message) => Err(CoreError::Query(message)),
                ExplainBehaviour::WaitForCancel => {
                    if let Some(token) = &request.cancel {
                        token.cancelled().await;
                    }
                    Err(CoreError::Cancelled)
                }
            }
        }

        async fn apply_edits(&self, batch: EditBatch) -> CoreResult<EditOutcome> {
            self.executed.record_edit(&self.profile, &batch);
            match self.executed.edit_behaviour() {
                EditBehaviour::Echo => Ok(EditOutcome {
                    rows: batch
                        .rows
                        .iter()
                        .map(|row| {
                            row.cells
                                .iter()
                                .map(|cell| match &cell.new {
                                    EditValue::Null => CellValue::Null,
                                    EditValue::Text(text) => CellValue::Text(text.clone()),
                                })
                                .collect()
                        })
                        .collect(),
                }),
                EditBehaviour::Readback(rows) => Ok(EditOutcome { rows }),
                EditBehaviour::Conflict { row, matched } => {
                    Err(CoreError::EditConflict { row, matched })
                }
                EditBehaviour::CommitUnknown => Err(CoreError::CommitUnknown(
                    "connection lost while committing".to_string(),
                )),
                EditBehaviour::Error(message) => Err(CoreError::Query(message)),
            }
        }
    }

    /// Multi-database provider that names each table after the database its session serves.
    struct MultiDatabaseProvider {
        profile: ConnectionProfile,
        counters: Arc<MultiDatabaseCounters>,
    }

    #[derive(Default)]
    struct MultiDatabaseCounters {
        connects: AtomicUsize,
        list_tables: std::sync::Mutex<Vec<String>>,
    }

    impl MultiDatabaseCounters {
        fn connects(&self) -> usize {
            self.connects.load(Ordering::SeqCst)
        }

        fn record_connect(&self) {
            self.connects.fetch_add(1, Ordering::SeqCst);
        }

        fn record_table_list(&self, database: &str) {
            self.list_tables
                .lock()
                .expect("table list lock")
                .push(database.to_string());
        }

        fn table_lists(&self, database: &str) -> usize {
            self.list_tables
                .lock()
                .expect("table list lock")
                .iter()
                .filter(|listed| listed.as_str() == database)
                .count()
        }
    }

    #[async_trait]
    impl ConnectionProvider for MultiDatabaseProvider {
        fn id(&self) -> uuid::Uuid {
            self.profile.id
        }

        fn kind(&self) -> ServiceKind {
            self.profile.kind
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

        fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl SqlProvider for MultiDatabaseProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec![
                "SLOT_DEV".to_string(),
                "archive".to_string(),
                "postgres".to_string(),
            ])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            let database = self.profile.database.as_deref().unwrap_or("postgres");
            self.counters.record_table_list(database);
            Ok(vec![TableRef {
                schema: Some("public".to_string()),
                name: format!("{database}_table"),
                kind: "table".to_string(),
                row_estimate: None,
            }])
        }

        async fn describe_table(&self, _table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
            Ok(Vec::new())
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }
    }

    struct MultiDatabaseFactory {
        counters: Arc<MultiDatabaseCounters>,
    }

    #[async_trait]
    impl ProviderFactory for MultiDatabaseFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            self.counters.record_connect();
            Ok(Arc::new(MultiDatabaseProvider {
                profile: profile.clone(),
                counters: self.counters.clone(),
            }))
        }
    }

    fn install_multi_database_services(
        cx: &mut gpui_kit::App,
        counters: Arc<MultiDatabaseCounters>,
    ) -> Arc<TestAiAssistant> {
        let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        let profiles = Arc::new(ProfileService::new(
            Arc::new(InMemoryProfileStore::new()),
            secrets.clone(),
        ));
        let providers = ProviderRegistry::new();
        providers.register(Arc::new(MultiDatabaseFactory { counters }));
        let ai = Arc::new(TestAiAssistant::new());
        cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
        cx.set_global(AppServices {
            profiles,
            secrets,
            providers: Arc::new(providers),
            ai: ai.clone(),
            startup_warning: None,
            ssh_host_keys: AppServices::noop_ssh_host_keys(),
        });
        ai
    }

    fn build_multi_database_panel(
        cx: &mut TestAppContext,
    ) -> (
        Entity<SqlPanel>,
        &mut VisualTestContext,
        Arc<MultiDatabaseCounters>,
        Arc<TestAiAssistant>,
    ) {
        cx.executor().allow_parking();
        let counters = Arc::new(MultiDatabaseCounters::default());
        let counters_for_cx = counters.clone();
        let ai = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            install_multi_database_services(cx, counters_for_cx)
        });

        let captured: Rc<RefCell<Option<Entity<SqlPanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profile = layout_profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| SqlPanel::new(profile, profiles, connections, window, cx));
            *capture.borrow_mut() = Some(panel.clone());
            gpui_kit::component::Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the panel");
        (panel, vcx, counters, ai)
    }

    fn loaded_tables_for(
        connections: &Entity<ConnectionManager>,
        id: uuid::Uuid,
        database: &str,
        cx: &mut VisualTestContext,
    ) -> bool {
        connections.read_with(cx, |manager, _| {
            manager
                .catalog(id)
                .and_then(|catalog| catalog.tables(Some(database), None))
                .is_some_and(|entry| entry.is_loaded())
        })
    }

    struct LayoutFactory {
        executed: Arc<Executed>,
        kind: ServiceKind,
    }

    #[async_trait]
    impl ProviderFactory for LayoutFactory {
        fn kind(&self) -> ServiceKind {
            self.kind
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(LayoutSqlProvider {
                profile: profile.clone(),
                executed: self.executed.clone(),
                session_id: BASE_SESSION_ID,
            }))
        }
    }

    fn layout_profile() -> ConnectionProfile {
        layout_profile_for(ServiceKind::Postgres)
    }

    fn layout_profile_for(kind: ServiceKind) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "layout",
            kind,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(uuid::Uuid::nil()),
            },
        );
        profile.auth = AuthMethod::Credentials {
            username: "kestrel".to_string(),
            secret_key: SecretKey::for_profile(profile.id),
        };
        profile
    }

    fn install_services(cx: &mut gpui_kit::App, executed: Arc<Executed>) -> Arc<TestAiAssistant> {
        let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        let profiles = Arc::new(ProfileService::new(
            Arc::new(InMemoryProfileStore::new()),
            secrets.clone(),
        ));
        let providers = ProviderRegistry::new();
        providers.register(Arc::new(LayoutFactory {
            executed: executed.clone(),
            kind: ServiceKind::Postgres,
        }));
        providers.register(Arc::new(LayoutFactory {
            executed: executed.clone(),
            kind: ServiceKind::Mssql,
        }));
        providers.register(Arc::new(LayoutFactory {
            executed,
            kind: ServiceKind::MySql,
        }));
        let ai = Arc::new(TestAiAssistant::new());

        cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
        cx.set_global(AppServices {
            profiles,
            secrets,
            providers: Arc::new(providers),
            ai: ai.clone(),
            startup_warning: None,
            ssh_host_keys: AppServices::noop_ssh_host_keys(),
        });
        ai
    }

    /// Renders one SQL console for the fake layout connection and captures its entity.
    fn build_panel(cx: &mut TestAppContext) -> (Entity<SqlPanel>, &mut VisualTestContext) {
        build_panel_with(cx, Arc::new(Executed::default()))
    }

    /// Renders one SQL console whose statements are recorded into `executed`.
    fn build_panel_with(
        cx: &mut TestAppContext,
        executed: Arc<Executed>,
    ) -> (Entity<SqlPanel>, &mut VisualTestContext) {
        let (panel, vcx, _ai) = build_panel_with_ai(cx, executed);
        (panel, vcx)
    }

    /// Renders one SQL console together with the test AI assistant installed globally.
    fn build_panel_with_ai(
        cx: &mut TestAppContext,
        executed: Arc<Executed>,
    ) -> (
        Entity<SqlPanel>,
        &mut VisualTestContext,
        Arc<TestAiAssistant>,
    ) {
        build_panel_with_profile_ai(cx, layout_profile(), executed)
    }

    /// Renders one SQL console for `profile` together with the test AI assistant.
    fn build_panel_with_profile_ai(
        cx: &mut TestAppContext,
        profile: ConnectionProfile,
        executed: Arc<Executed>,
    ) -> (
        Entity<SqlPanel>,
        &mut VisualTestContext,
        Arc<TestAiAssistant>,
    ) {
        // Connection results cross a real Tokio worker, so the test scheduler must not treat the
        // wakeups from those threads as non-determinism.
        cx.executor().allow_parking();
        let ai = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            install_services(cx, executed)
        });

        let captured: Rc<RefCell<Option<Entity<SqlPanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| SqlPanel::new(profile, profiles, connections, window, cx));
            *capture.borrow_mut() = Some(panel.clone());
            gpui_kit::component::Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the panel");
        (panel, vcx, ai)
    }

    /// Focuses the editor so keyboard input reaches it.
    fn focus_editor(editor: &Entity<EditorState>, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            window.activate_window();
            editor.update(cx, |editor, cx| editor.focus(window, cx));
            let _ = window.draw(cx);
        });
        cx.run_until_parked();
    }

    /// Drives the test scheduler until `ready` holds, letting real I/O threads report back.
    fn settle(cx: &mut VisualTestContext, mut ready: impl FnMut(&mut VisualTestContext) -> bool) {
        for _ in 0..600 {
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        cx.run_until_parked();
    }

    fn sql_edit_target() -> Arc<EditTarget> {
        Arc::new(EditTarget {
            dialect: Dialect::Postgres,
            database: None,
            schema: "public".to_string(),
            table: "users".to_string(),
            columns: vec![
                Some(EditColumn {
                    name: "id".to_string(),
                    sql_type: "integer".to_string(),
                    class: ValueClass::Integer,
                    nullable: false,
                    editable: Err("primary key columns cannot be edited".to_string()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "name".to_string(),
                    sql_type: "text".to_string(),
                    class: ValueClass::Text,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "score".to_string(),
                    sql_type: "integer".to_string(),
                    class: ValueClass::Integer,
                    nullable: false,
                    editable: Ok(()),
                    comparable: true,
                }),
            ],
            key: vec![0],
        })
    }

    fn editable_result() -> TabularResult {
        let mut result = TabularResult::new(
            vec![
                ColumnMeta {
                    name: "id".to_string(),
                    type_name: Some("int4".to_string()),
                    nullable: Some(false),
                },
                ColumnMeta {
                    name: "name".to_string(),
                    type_name: Some("text".to_string()),
                    nullable: Some(true),
                },
                ColumnMeta {
                    name: "score".to_string(),
                    type_name: Some("int4".to_string()),
                    nullable: Some(false),
                },
            ],
            vec![
                vec![
                    CellValue::Int(1),
                    CellValue::text("Alice"),
                    CellValue::Int(10),
                ],
                vec![
                    CellValue::Int(2),
                    CellValue::text("Cara"),
                    CellValue::Int(20),
                ],
            ],
        );
        result.editability = Editability::Editable(sql_edit_target());
        result
    }

    fn table_cell_id(row_ix: usize, col_ix: usize) -> ElementId {
        ElementId::from(("table-cell", ((row_ix as u64) << 32) | col_ix as u64))
    }

    fn ready_panel(
        cx: &mut TestAppContext,
        executed: Arc<Executed>,
    ) -> (Entity<SqlPanel>, &mut VisualTestContext) {
        let (panel, vcx) = build_panel_with(cx, executed);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        (panel, vcx)
    }

    fn install_editable_result(panel: &Entity<SqlPanel>, vcx: &mut VisualTestContext) {
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.apply_query_outcome(Ok(editable_result()), window, cx);
            });
        });
        vcx.run_until_parked();
    }

    fn select_grid_cell(
        panel: &Entity<SqlPanel>,
        vcx: &mut VisualTestContext,
        row_ix: usize,
        grid_col: usize,
    ) {
        panel.update(vcx, |panel, cx| {
            panel.table.state().update(cx, |table, cx| {
                table.set_selected_cell(row_ix, grid_col, cx);
            });
        });
        vcx.run_until_parked();
    }

    fn table_edits(
        panel: &Entity<SqlPanel>,
        vcx: &mut VisualTestContext,
    ) -> crate::panels::result_edit::EditBuffer {
        panel.read_with(vcx, |panel, cx| panel.table.edits(cx))
    }

    fn assert_endpoint_change_invalidates_editing(
        panel: &Entity<SqlPanel>,
        vcx: &mut VisualTestContext,
        mutate: impl FnOnce(&mut ConnectionProfile),
    ) {
        install_editable_result(panel, vcx);
        select_grid_cell(panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel
                    .table
                    .start_cell_edit(1, 1, window, cx)
                    .expect("edit starts");
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.active_editor_cell(cx)),
            Some((1, 1))
        );
        let generation_before = panel.read_with(vcx, |panel, _| panel.result_generation);

        let mut updated = panel.read_with(vcx, |panel, _| panel.profile().clone());
        mutate(&mut updated);
        panel.update(vcx, |panel, cx| {
            panel.set_profile(updated, cx);
        });
        vcx.run_until_parked();

        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.active_editor_cell(cx)),
            None,
            "endpoint change must cancel the inline editor"
        );
        assert!(
            table_edits(panel, vcx).is_empty(),
            "endpoint change must clear pending edits"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_generation),
            generation_before + 1,
            "endpoint change must invalidate in-flight submits"
        );
        let reason = "Connection changed; re-run the query";
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.editability(cx)),
            Editability::Unavailable(reason.to_string())
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel
                    .last_result
                    .as_ref()
                    .expect("result")
                    .editability
                    .clone()
            }),
            Editability::Unavailable(reason.to_string())
        );
    }

    fn table_cell_value(
        panel: &Entity<SqlPanel>,
        vcx: &mut VisualTestContext,
        row_ix: usize,
        data_col: usize,
    ) -> Option<CellValue> {
        panel.read_with(vcx, |panel, cx| {
            panel
                .table
                .state()
                .read(cx)
                .delegate()
                .cell_value(row_ix, data_col)
        })
    }

    fn button_disabled(vcx: &mut VisualTestContext, id: &'static str) -> bool {
        vcx.update(|window, _| {
            window
                .try_find(id)
                .is_some_and(|snapshot| snapshot.disabled() == Some(true))
        })
    }

    fn button_enabled(vcx: &mut VisualTestContext, id: &'static str) -> bool {
        vcx.update(|window, _| {
            window
                .try_find(id)
                .is_some_and(|snapshot| snapshot.disabled() != Some(true))
        })
    }

    fn click_id(vcx: &mut VisualTestContext, id: &'static str) {
        vcx.update(|window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        });
        vcx.run_until_parked();
    }

    fn editor_text_and_caret(
        editor: &Entity<EditorState>,
        cx: &mut VisualTestContext,
    ) -> (String, usize) {
        editor.read_with(cx, |editor, _| {
            (editor.value().to_string(), editor.cursor())
        })
    }

    fn set_editor_sql_and_selection(
        editor: &Entity<EditorState>,
        cx: &mut VisualTestContext,
        sql: &str,
        selection: std::ops::Range<usize>,
    ) {
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.set_value(sql, window, cx);
                editor.set_selections(vec![(selection, false)], cx);
            });
        });
        cx.run_until_parked();
    }

    fn press_ctrl_enter(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.press(shortcuts::RUN_QUERY, cx));
        cx.run_until_parked();
    }

    fn press_alt_f1(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.press("alt-f1", cx));
        cx.run_until_parked();
    }

    fn object_info_state(
        panel: &Entity<SqlPanel>,
        cx: &mut VisualTestContext,
    ) -> Option<ObjectInfoState> {
        panel.read_with(cx, |panel, cx| {
            panel
                .info_view
                .as_ref()
                .map(|view| view.read(cx).state().clone())
        })
    }

    fn trigger_explain(panel: &Entity<SqlPanel>, cx: &mut VisualTestContext, mode: ExplainMode) {
        cx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.request_explain(mode, window, cx));
        });
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn tab_expands_sel_into_a_select_statement(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        vcx.run_until_parked();
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        focus_editor(&editor, vcx);

        vcx.update(|window, cx| window.input("sel", cx));
        vcx.update(|window, cx| window.press("tab", cx));

        let (text, caret) = editor_text_and_caret(&editor, vcx);
        assert_eq!(text, "SELECT * FROM ");
        assert_eq!(caret, 14);
    }

    #[gpui_kit::test]
    fn tab_expands_selw_and_stops_before_the_where_clause(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        vcx.run_until_parked();
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        focus_editor(&editor, vcx);

        vcx.update(|window, cx| window.input("selw", cx));
        vcx.update(|window, cx| window.press("tab", cx));

        let (text, caret) = editor_text_and_caret(&editor, vcx);
        assert_eq!(text, "SELECT * FROM  WHERE ");
        assert_eq!(caret, 14);
    }

    #[gpui_kit::test]
    fn tab_propagates_when_no_trigger_matches(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        vcx.run_until_parked();
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        focus_editor(&editor, vcx);

        vcx.update(|window, cx| window.input("SELECT sele", cx));
        vcx.update(|window, cx| window.press("tab", cx));

        let (text, _) = editor_text_and_caret(&editor, vcx);
        assert!(text.contains("SELECT sele"), "{text}");
        assert!(!text.contains("SELECT * FROM"), "{text}");
    }

    #[gpui_kit::test]
    fn a_comment_opened_on_an_earlier_line_suppresses_tab_and_completion(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        vcx.run_until_parked();
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        focus_editor(&editor, vcx);

        vcx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.set_value("/* comment\nsel", window, cx);
                let end = editor.text().len();
                editor.set_selections(vec![(end..end, false)], cx);
            });
        });
        vcx.run_until_parked();

        vcx.update(|window, cx| window.press("tab", cx));
        vcx.run_until_parked();
        let (text, _) = editor_text_and_caret(&editor, vcx);
        assert!(text.contains("/* comment\nsel"), "{text:?}");
        assert!(!text.contains("SELECT * FROM"), "{text:?}");

        vcx.update(|window, cx| window.press("ctrl-space", cx));
        vcx.run_until_parked();
        let labels = editor.read_with(vcx, |editor, _| {
            editor
                .completion_menu_state()
                .items
                .iter()
                .map(|item| item.label.clone())
                .collect::<Vec<_>>()
        });
        assert!(!labels.iter().any(|label| label == "sel"), "{labels:?}");
    }

    #[gpui_kit::test]
    fn ctrl_space_opens_completion_for_an_empty_word(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        vcx.run_until_parked();
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        focus_editor(&editor, vcx);

        vcx.update(|window, cx| window.input("SELECT * FROM ", cx));
        vcx.update(|window, cx| window.press("ctrl-space", cx));
        vcx.run_until_parked();

        let (open, labels) = editor.read_with(vcx, |editor, _| {
            let menu = editor.completion_menu_state();
            (
                menu.open,
                menu.items
                    .iter()
                    .map(|item| item.label.clone())
                    .collect::<Vec<_>>(),
            )
        });
        assert!(open, "Ctrl+Space opens the completion popup");
        assert!(labels.iter().any(|label| label == "sel"), "{labels:?}");
    }

    #[gpui_kit::test]
    fn completion_popup_inserts_a_snippet_and_rewinds_to_the_caret_marker(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        vcx.run_until_parked();
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        focus_editor(&editor, vcx);

        // The exact `ct` trigger is the first row of the invoked popup.
        vcx.update(|window, cx| window.input("ct", cx));
        vcx.update(|window, cx| window.press("ctrl-space", cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press("enter", cx));
        vcx.run_until_parked();

        let (text, caret) = editor_text_and_caret(&editor, vcx);
        assert_eq!(text, "CREATE TABLE  (\n    id BIGSERIAL PRIMARY KEY\n);");
        assert_eq!(caret, 13);
    }

    #[gpui_kit::test]
    fn ai_generate_passes_schema_context_and_replaces_editor(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx, ai) = build_panel_with_ai(cx, executed);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        // The console automatically loads the tables of the active (primary) database once the
        // session is ready; the AI request must include them as schema context.
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        settle(vcx, |vcx| {
            loaded_tables_for(&connections, id, "postgres", vcx)
        });

        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| panel.toggle_ai_bar(cx));
        });
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let prompt = panel.read_with(vcx, |panel, _| panel.ai_prompt.clone());
        vcx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.set_value("SELECT * FROM charcters", window, cx);
            });
            prompt.update(cx, |prompt, cx| {
                prompt.set_value("show the top scores", window, cx);
            });
        });

        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.start_ai(SqlAssistMode::Generate, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.ai_response.is_some())
        });

        let requests = ai.sql_requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.mode, SqlAssistMode::Generate);
        assert_eq!(request.dialect, Dialect::Postgres);
        assert_eq!(request.prompt, "show the top scores");
        assert_eq!(
            request.current_sql.as_deref(),
            Some("SELECT * FROM charcters")
        );
        assert_eq!(request.error_message, None);
        assert!(
            request
                .schema_context
                .iter()
                .any(|table| table.contains("characters")),
            "loaded tables become schema context: {:?}",
            request.schema_context
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.ai_response.clone()),
            Some(kestrel_core::SqlAssistResponse {
                sql: Some("SELECT id, name FROM public.characters;".to_string()),
                explanation: "Demo AI explanation".to_string(),
            })
        );

        // The response card renders with working Replace Editor / Insert SQL buttons.
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.debug_bounds("sql-ai-card").is_some(),
            "the AI response card renders above the editor"
        );
        vcx.update(|window, cx| window.click("sql-ai-replace", cx));
        vcx.run_until_parked();
        let (text, _) = editor_text_and_caret(&editor, vcx);
        assert_eq!(text, "SELECT id, name FROM public.characters;");

        vcx.update(|window, cx| {
            editor.update(cx, |editor, cx| editor.set_value("SELECT ", window, cx));
        });
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click("sql-ai-insert", cx));
        vcx.run_until_parked();
        let (text, _) = editor_text_and_caret(&editor, vcx);
        assert!(
            text.contains("SELECT id, name FROM public.characters;"),
            "Insert SQL appends the generated statement at the caret: {text:?}"
        );
    }

    #[gpui_kit::test]
    fn ai_fix_requires_a_failed_query_and_sends_the_error(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx, ai) = build_panel_with_ai(cx, executed);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        vcx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.set_value("SELECT * FROM charcters", window, cx);
            });
        });

        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.start_ai(SqlAssistMode::FixError, cx);
            });
        });
        assert!(
            panel.read_with(vcx, |panel, _| panel.ai_error.is_some()),
            "Fix Error is rejected while no query failed"
        );
        assert!(ai.sql_requests().is_empty());

        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| {
                panel.status =
                    RunStatus::Error("relation \"charcters\" does not exist".to_string());
                panel.start_ai(SqlAssistMode::FixError, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.ai_response.is_some())
        });
        let requests = ai.sql_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].mode, SqlAssistMode::FixError);
        assert_eq!(
            requests[0].error_message.as_deref(),
            Some("relation \"charcters\" does not exist")
        );
        assert_eq!(
            requests[0].current_sql.as_deref(),
            Some("SELECT * FROM charcters")
        );
    }

    struct SqlTabHost {
        panel: Entity<SqlPanel>,
        visible: bool,
    }

    impl Render for SqlTabHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            if self.visible {
                div()
                    .size_full()
                    .child(self.panel.clone())
                    .into_any_element()
            } else {
                div()
                    .id("sql-other-tab")
                    .debug_selector(|| "sql-other-tab".to_string())
                    .size_full()
                    .into_any_element()
            }
        }
    }

    #[gpui_kit::test]
    fn vertical_split_starts_compact_and_survives_tab_switch(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            install_services(cx, executed);
        });

        let captured_panel: Rc<RefCell<Option<Entity<SqlPanel>>>> = Rc::default();
        let captured_host: Rc<RefCell<Option<Entity<SqlTabHost>>>> = Rc::default();
        let capture_panel = captured_panel.clone();
        let capture_host = captured_host.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profile = layout_profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| SqlPanel::new(profile, profiles, connections, window, cx));
            capture_panel.borrow_mut().replace(panel.clone());
            let host = cx.new(|_| SqlTabHost {
                panel,
                visible: true,
            });
            capture_host.borrow_mut().replace(host.clone());
            gpui_kit::component::Root::new(host, window, cx)
        });
        let panel = captured_panel
            .borrow_mut()
            .take()
            .expect("the window builds the SQL panel");
        let host = captured_host
            .borrow_mut()
            .take()
            .expect("the window builds the tab host");
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));

        let editor = vcx
            .debug_bounds("sql-editor-pane")
            .expect("the editor pane is painted");
        let result = vcx
            .debug_bounds("sql-result-pane")
            .expect("the result pane is painted");
        assert!(
            editor.size.height > result.size.height,
            "the SQL editor must start taller than the result pane: editor {editor:?}, result {result:?}"
        );
        assert!(
            result.size.height >= px(180.) && result.size.height <= px(250.),
            "the default result pane should be compact (~220px), got {:?}",
            result.size.height
        );

        // Drag the vertical divider up to grow the result pane.
        let body = vcx
            .debug_bounds("sql-body")
            .expect("the split body is painted");
        let from = point(body.center().x, result.top() - px(2.));
        let to = point(from.x, from.y - px(110.));
        vcx.update(|window, cx| window.drag(from, to, cx));
        vcx.update(|window, cx| window.render_frame(cx));
        let dragged_result = vcx
            .debug_bounds("sql-result-pane")
            .expect("the resized result pane is painted");
        assert!(
            dragged_result.size.height > result.size.height + px(60.),
            "dragging the divider must resize the split: before {result:?}, after {dragged_result:?}"
        );
        let split_before =
            panel.read_with(vcx, |panel, cx| panel.split_state.read(cx).sizes().clone());

        // Simulate switching to another tab, which unmounts the panel subtree.
        host.update(vcx, |host, cx| {
            host.visible = false;
            cx.notify();
        });
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.debug_bounds("sql-editor-pane").is_none(),
            "the hidden tab unmounts the SQL panel"
        );

        // Switching back re-mounts the panel with the dragged split intact.
        host.update(vcx, |host, cx| {
            host.visible = true;
            cx.notify();
        });
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.render_frame(cx));
        let restored_result = vcx
            .debug_bounds("sql-result-pane")
            .expect("the restored result pane is painted");
        assert!(
            (restored_result.size.height - dragged_result.size.height).abs() <= px(1.),
            "the dragged vertical split must survive a tab switch: dragged {dragged_result:?}, restored {restored_result:?}"
        );
        let split_after =
            panel.read_with(vcx, |panel, cx| panel.split_state.read(cx).sizes().clone());
        assert_eq!(
            split_after, split_before,
            "the resizable state sizes must survive a tab switch"
        );
    }

    #[gpui_kit::test]
    fn sql_editor_and_result_panes_fill_body_without_nested_island_borders(
        cx: &mut TestAppContext,
    ) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = build_panel_with(cx, executed);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));

        let body = vcx
            .debug_bounds("sql-body")
            .expect("the SQL body is painted");
        let editor = vcx
            .debug_bounds("sql-editor-pane")
            .expect("the SQL editor pane is painted");
        let result = vcx
            .debug_bounds("sql-result-pane")
            .expect("the SQL result pane is painted");

        assert!(
            vcx.debug_bounds("sql-editor-island").is_none()
                && vcx.debug_bounds("sql-result-island").is_none(),
            "SQL panes must not nest extra islands inside the center island"
        );
        assert!(
            (editor.left() - body.left()).abs() <= px(1.)
                && (editor.right() - body.right()).abs() <= px(1.)
                && (result.left() - body.left()).abs() <= px(1.)
                && (result.right() - body.right()).abs() <= px(1.),
            "SQL panes must align flush with the body edges: body {body:?}, editor {editor:?}, result {result:?}"
        );
        let vertical_gap = (result.top() - editor.bottom()).as_f32();
        assert!(
            (vertical_gap - 6.0).abs() <= 1.0,
            "the editor-to-result canvas gutter must be ~6px, got {vertical_gap}px (editor {editor:?}, result {result:?})"
        );
    }

    #[gpui_kit::test]
    fn sql_toolbar_is_single_row_and_never_overlaps_the_body(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            install_services(cx, Arc::new(Executed::default()));
        });
        // The connection result crosses a real Tokio worker, so let the test scheduler park.
        cx.executor().allow_parking();

        let (_, cx) = cx.add_window_view(|window, cx| {
            let profile = layout_profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| SqlPanel::new(profile, profiles, connections, window, cx));
            gpui_kit::component::Root::new(panel, window, cx)
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));

        let panel = cx
            .debug_bounds("sql-panel")
            .expect("the panel records its layout bounds");
        let toolbar = cx
            .debug_bounds("sql-toolbar")
            .expect("the toolbar records its layout bounds");
        let body = cx
            .debug_bounds("sql-body")
            .expect("the body records its layout bounds");

        assert!(
            toolbar.bottom() <= body.top() + px(1.),
            "toolbar bottom {:?} must not extend into body top {:?}",
            toolbar.bottom(),
            body.top()
        );
        assert!(
            toolbar.size.height <= px(44.),
            "toolbar must stay a single row, got {:?}",
            toolbar.size.height
        );
        let page_size = cx
            .debug_bounds("sql-page-size")
            .expect("the page size dropdown records its bounds");
        assert!(
            (page_size.center().y - toolbar.center().y).as_f32().abs() <= 1.0,
            "the page size dropdown must be vertically centered in the toolbar"
        );
        let db_switcher = cx
            .debug_bounds("sql-db-switcher")
            .expect("the database switcher records its bounds");
        assert!(
            (db_switcher.center().y - toolbar.center().y).as_f32().abs() <= 1.0,
            "the database switcher must be vertically centered in the toolbar"
        );
        assert!(
            db_switcher.right() <= toolbar.right() + px(1.),
            "the database switcher must stay inside the toolbar"
        );
        assert!(
            body.size.width >= panel.size.width * 0.95,
            "the editor and result table must take the full panel width, body {:?} vs panel {:?}",
            body.size.width,
            panel.size.width
        );
    }

    #[gpui_kit::test]
    fn default_page_size_is_500_and_all_sends_no_max_rows(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = build_panel_with(cx, executed.clone());
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        assert_eq!(panel.read_with(vcx, |panel, _| panel.row_limit), Some(500));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.default_limit),
            Some(500)
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql("SELECT 1".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.running.is_none())
                && !executed.statements().is_empty()
        });
        assert_eq!(executed.statements()[0].max_rows, Some(500));

        // Selecting "All" in the page size dropdown sets `row_limit` to `None`.
        panel.update(vcx, |panel, cx| {
            panel.row_limit = None;
            cx.notify();
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql("SELECT 2".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.running.is_none())
                && executed.statements().len() == 2
        });
        let statements = executed.statements();
        assert_eq!(statements[1].max_rows, None, "\"All\" sends max_rows: None");
    }

    #[test]
    fn page_size_labels_are_compact_and_grouped() {
        assert_eq!(format_page_size(Some(500)), "500");
        assert_eq!(format_page_size(Some(1_000)), "1,000");
        assert_eq!(format_page_size(Some(5_000)), "5,000");
        assert_eq!(format_page_size(None), "All");
    }

    #[gpui_kit::test]
    fn ctrl_enter_runs_only_the_statement_under_the_caret(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = build_panel_with(cx, executed.clone());
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT 1;\n\nSELECT 2;";
        let caret = sql.find("SELECT 2").unwrap() + 3;
        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        focus_editor(&editor, vcx);

        press_ctrl_enter(vcx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.running.is_none())
                && !executed.statements().is_empty()
        });

        let statements = executed.statements();
        assert_eq!(statements.len(), 1);
        assert_eq!(statements[0].sql, "SELECT 2");
        assert_eq!(
            editor_text_and_caret(&editor, vcx).0,
            sql,
            "running at the caret must not modify the editor buffer"
        );
    }

    #[gpui_kit::test]
    fn ctrl_enter_runs_the_innermost_subquery_under_the_caret(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = build_panel_with(cx, executed.clone());
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT * FROM a WHERE id IN (SELECT id FROM b)";
        let caret = sql.find("SELECT id FROM b").unwrap() + 4;
        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        focus_editor(&editor, vcx);

        press_ctrl_enter(vcx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.running.is_none())
                && !executed.statements().is_empty()
        });

        let statements = executed.statements();
        assert_eq!(statements.len(), 1);
        assert_eq!(statements[0].sql, "SELECT id FROM b");
        assert_eq!(editor_text_and_caret(&editor, vcx).0, sql);
    }

    #[gpui_kit::test]
    fn ctrl_enter_whole_script_mode_sends_the_full_buffer(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = build_panel_with(cx, executed.clone());
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        panel.update(vcx, |panel, cx| {
            panel.execution_mode = QueryExecutionMode::WholeScript;
            cx.notify();
        });

        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT 1;\n\nSELECT 2;\n\nSELECT 3;";
        let caret = sql.find("SELECT 2").unwrap();
        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        focus_editor(&editor, vcx);

        press_ctrl_enter(vcx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.running.is_none())
                && executed.statements().len() == 3
        });

        let statements: Vec<String> = executed
            .statements()
            .into_iter()
            .map(|statement| statement.sql)
            .collect();
        assert_eq!(
            statements,
            vec![
                "SELECT 1".to_string(),
                "SELECT 2".to_string(),
                "SELECT 3".to_string()
            ]
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel
                    .result_tabs
                    .iter()
                    .map(|tab| tab.title.clone())
                    .collect::<Vec<_>>()
            }),
            vec![
                "Result 1".to_string(),
                "Result 2".to_string(),
                "Result 3".to_string()
            ]
        );
    }

    #[gpui_kit::test]
    fn ctrl_enter_statement_mode_runs_the_full_outer_statement(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = build_panel_with(cx, executed.clone());
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        panel.update(vcx, |panel, cx| {
            panel.execution_mode = QueryExecutionMode::Statement;
            cx.notify();
        });

        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT * FROM a WHERE id IN (SELECT id FROM b)";
        let caret = sql.find("SELECT id FROM b").unwrap() + 4;
        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        focus_editor(&editor, vcx);

        press_ctrl_enter(vcx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.running.is_none())
                && !executed.statements().is_empty()
        });

        let statements = executed.statements();
        assert_eq!(statements.len(), 1);
        assert_eq!(statements[0].sql, sql);
    }

    fn execution_frame_ranges(
        panel: &Entity<SqlPanel>,
        cx: &mut VisualTestContext,
    ) -> Vec<std::ops::Range<usize>> {
        let mut ranges = panel.read_with(cx, |panel, cx| panel.execution_frame.get_ranges(cx));
        // The active target paints both a fill and a frame over the same range.
        ranges.dedup();
        ranges
    }

    fn move_editor_caret(editor: &Entity<EditorState>, cx: &mut VisualTestContext, caret: usize) {
        cx.update(|_, cx| {
            editor.update(cx, |editor, cx| {
                editor.set_selections(vec![(caret..caret, false)], cx);
            });
        });
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn execution_frame_outlines_the_statement_under_the_caret(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        vcx.run_until_parked();
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT 1;\n\nSELECT 2;";
        let first = "SELECT 1";
        let second = "SELECT 2";
        let second_start = sql.find(second).unwrap();

        let first_caret = sql.find(first).unwrap() + 3;
        set_editor_sql_and_selection(&editor, vcx, sql, first_caret..first_caret);
        assert_eq!(
            execution_frame_ranges(&panel, vcx),
            vec![0..first.len()],
            "caret in the first query frames only the first query"
        );

        move_editor_caret(&editor, vcx, second_start + 3);
        assert_eq!(
            execution_frame_ranges(&panel, vcx),
            vec![second_start..second_start + second.len()],
            "moving the caret to the second query moves the frame"
        );
    }

    #[gpui_kit::test]
    fn execution_frame_paints_a_fill_frame_and_gutter_bar_over_the_target(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        vcx.run_until_parked();
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT 1;";
        let target = "SELECT 1";
        set_editor_sql_and_selection(&editor, vcx, sql, 3..3);

        let frame_ranges = panel.read_with(vcx, |panel, cx| panel.execution_frame.get_ranges(cx));
        let gutter_ranges = panel.read_with(vcx, |panel, cx| panel.execution_gutter.get_ranges(cx));
        assert_eq!(
            frame_ranges,
            vec![0..target.len(), 0..target.len()],
            "the target carries both the subtle fill and the frame outline"
        );
        assert_eq!(gutter_ranges, vec![0..target.len()]);
    }

    #[gpui_kit::test]
    fn execution_frame_follows_subquery_mode_and_selection(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        vcx.run_until_parked();
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT * FROM a WHERE id IN (SELECT id FROM b)";
        let inner = "SELECT id FROM b";
        let inner_start = sql.find(inner).unwrap();
        let inner_caret = inner_start + 4;
        set_editor_sql_and_selection(&editor, vcx, sql, inner_caret..inner_caret);

        assert_eq!(
            execution_frame_ranges(&panel, vcx),
            vec![inner_start..inner_start + inner.len()],
            "caret inside the inner SELECT frames only the subquery"
        );

        panel.update(vcx, |panel, cx| {
            panel.set_execution_mode(QueryExecutionMode::Statement, cx);
        });
        vcx.run_until_parked();
        assert_eq!(
            execution_frame_ranges(&panel, vcx),
            vec![0..sql.len()],
            "Statement mode frames the whole outer statement"
        );

        panel.update(vcx, |panel, cx| {
            panel.set_execution_mode(QueryExecutionMode::WholeScript, cx);
        });
        vcx.run_until_parked();
        assert!(
            execution_frame_ranges(&panel, vcx).is_empty(),
            "WholeScript mode executes the whole buffer, so no frame is drawn"
        );

        panel.update(vcx, |panel, cx| {
            panel.set_execution_mode(QueryExecutionMode::SmallestSubqueryOrStatement, cx);
        });
        vcx.run_until_parked();
        assert_eq!(
            execution_frame_ranges(&panel, vcx),
            vec![inner_start..inner_start + inner.len()]
        );

        let selection_start = sql.find("FROM a").unwrap();
        let selection_end = selection_start + "FROM a".len();
        vcx.update(|_, cx| {
            editor.update(cx, |editor, cx| {
                editor.set_selections(vec![(selection_start..selection_end, false)], cx);
            });
        });
        vcx.run_until_parked();
        assert!(
            execution_frame_ranges(&panel, vcx).is_empty(),
            "a non-empty selection already highlights the executed SQL"
        );
    }

    #[gpui_kit::test]
    fn toolbar_exposes_the_execution_mode_dropdown(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));
        let toolbar = vcx
            .debug_bounds("sql-toolbar")
            .expect("the toolbar records its layout bounds");
        let mode = vcx
            .debug_bounds("sql-execution-mode")
            .expect("the execution mode dropdown records its bounds");
        assert!(
            (mode.center().y - toolbar.center().y).as_f32().abs() <= 1.0,
            "the execution mode dropdown must be vertically centered in the toolbar"
        );
        assert!(
            mode.right() <= toolbar.right() + px(1.),
            "the execution mode dropdown must stay inside the toolbar"
        );
        let explain = vcx
            .debug_bounds("sql-explain")
            .expect("the Explain dropdown records its bounds");
        assert!(
            (explain.center().y - toolbar.center().y).as_f32().abs() <= 1.0,
            "the Explain dropdown must be vertically centered in the toolbar"
        );
        assert!(
            explain.right() <= toolbar.right() + px(1.),
            "the Explain dropdown must stay inside the toolbar"
        );
    }

    #[gpui_kit::test]
    fn toolbar_hides_explain_for_mysql(cx: &mut TestAppContext) {
        let (_panel, vcx) = ready_panel_with_profile(
            cx,
            layout_profile_for(ServiceKind::MySql),
            Arc::new(Executed::default()),
        );
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("sql-execution-mode").is_some());
        assert!(vcx.debug_bounds("sql-explain").is_none());
    }

    #[gpui_kit::test]
    fn database_switcher_switches_database_and_auto_loads_tables(cx: &mut TestAppContext) {
        let (panel, vcx, _counters, _ai) = build_multi_database_panel(cx);
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());

        // Becoming ready warms the database list for the toolbar switcher.
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.status(id) == ConnectionStatus::Ready
                    && manager.catalog(id).is_some_and(|catalog| {
                        catalog
                            .databases()
                            .data()
                            .is_some_and(|databases| databases.iter().any(|db| db == "SLOT_DEV"))
                    })
            })
        });

        // This is the action the database switcher item invokes.
        panel.update(vcx, |panel, cx| {
            panel.set_active_database(Some("SLOT_DEV".to_string()), cx);
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_database().map(str::to_string)),
            Some("SLOT_DEV".to_string())
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.console_title()),
            "console_1 [layout / SLOT_DEV]"
        );
        settle(vcx, |vcx| {
            loaded_tables_for(&connections, id, "SLOT_DEV", vcx)
        });
        let tables = connections.read_with(vcx, |manager, _| {
            manager
                .catalog(id)
                .map(|catalog| catalog.tables_in_database("SLOT_DEV"))
                .unwrap_or_default()
        });
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].name, "SLOT_DEV_table");
    }

    #[gpui_kit::test]
    fn previewing_a_table_switches_the_console_to_its_database(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = build_panel_with(cx, executed.clone());
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        let table = TableRef {
            schema: Some("public".to_string()),
            name: "characters".to_string(),
            kind: "table".to_string(),
            row_estimate: None,
        };
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.preview_table(&table, Some("score_rp".to_string()), window, cx);
            });
        });

        // The console switches to the table's database instead of running against the profile's
        // default, and only runs once that database's own session is ready.
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_database().map(str::to_string)),
            Some("score_rp".to_string())
        );
        settle(vcx, |_| !executed.statements().is_empty());

        let statements = executed.statements();
        assert_eq!(
            statements[0].database.as_deref(),
            Some("score_rp"),
            "the preview runs on the database of the table"
        );
        assert_eq!(
            statements[0].sql,
            "SELECT * FROM \"public\".\"characters\" LIMIT 100"
        );

        // Switching back to the profile's default reuses the primary session.
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| panel.set_active_database(None, cx));
        });
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.session_status(cx)),
            ConnectionStatus::Ready,
            "without a database the panel runs on the primary session"
        );
    }

    #[gpui_kit::test]
    fn preview_table_uses_top_for_mssql(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx, _ai) = build_panel_with_profile_ai(
            cx,
            layout_profile_for(ServiceKind::Mssql),
            executed.clone(),
        );
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        let table = TableRef {
            schema: Some("dbo".to_string()),
            name: "users".to_string(),
            kind: "table".to_string(),
            row_estimate: None,
        };
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.preview_table(&table, None, window, cx);
            });
        });
        settle(vcx, |_| !executed.statements().is_empty());

        assert_eq!(
            executed.statements()[0].sql,
            "SELECT TOP (100) * FROM [dbo].[users]"
        );
    }

    #[gpui_kit::test]
    fn escape_clears_result_selection_before_cancelling_a_running_query(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        let result = Arc::new(TabularResult::new(
            vec![ColumnMeta::new("id")],
            vec![vec![CellValue::Int(1)]],
        ));
        let token = kestrel_core::CancellationToken::new();
        let handle = panel.update(vcx, |panel, cx| {
            panel.table.set_result(result, cx);
            panel
                .table
                .state()
                .update(cx, |table, cx| table.set_selected_cell(0, 1, cx));
            panel.running = Some((token.clone(), Task::ready(())));
            panel.status = RunStatus::Running {
                started: std::time::Instant::now(),
            };
            cx.notify();
            panel.table.focus_handle(cx)
        });
        vcx.update(|window, cx| {
            window.focus(&handle, cx);
            window.render_frame(cx);
        });

        // The first Escape only clears the grid selection; the running query keeps going.
        vcx.update(|window, cx| window.press("escape", cx));
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.selection(cx)),
            TableSelection::None
        );
        assert!(
            panel.read_with(vcx, |panel, _| panel.running.is_some()),
            "CancelQuery must not run while Escape cleared the selection"
        );
        assert!(!token.is_cancelled());
        assert!(
            panel.read_with(vcx, |panel, _| matches!(
                panel.status,
                RunStatus::Running { .. }
            )),
            "the query stays running after clearing the selection"
        );

        // A second Escape with no selection reaches the panel and cancels the query.
        vcx.update(|window, cx| window.press("escape", cx));
        assert!(token.is_cancelled());
        assert!(panel.read_with(vcx, |panel, _| panel.running.is_none()));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.status.clone()),
            RunStatus::Cancelled
        );
    }

    #[gpui_kit::test]
    fn copy_shortcuts_write_the_selected_cell_and_row_to_clipboard(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        let long = format!("{}\nsecond line", "z".repeat(240));
        let result = TabularResult::new(
            vec![ColumnMeta::new("payload"), ColumnMeta::new("note")],
            vec![vec![CellValue::text(long.clone()), CellValue::Null]],
        );
        let handle = vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.apply_query_outcome(Ok(result), window, cx);
                panel
                    .table
                    .state()
                    .update(cx, |table, cx| table.set_selected_cell(0, 1, cx));
                panel.table.focus_handle(cx)
            })
        });
        vcx.update(|window, cx| {
            window.focus(&handle, cx);
            window.render_frame(cx);
        });

        vcx.update(|window, cx| window.press(shortcuts::COPY_CELL, cx));
        let clipboard = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard.as_deref(), Some(long.as_str()));
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel.notice.as_ref().map(|notice| notice.text.clone())
            }),
            Some("Copied cell to clipboard".to_string())
        );

        panel.update(vcx, |panel, cx| {
            panel
                .table
                .state()
                .update(cx, |table, cx| table.set_selected_row(0, cx));
        });
        vcx.update(|window, cx| window.press(shortcuts::COPY_ROW, cx));
        let clipboard = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard.as_deref(), Some(format!("\"{long}\"\t").as_str()));
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel.notice.as_ref().map(|notice| notice.text.clone())
            }),
            Some("Copied row to clipboard".to_string())
        );
    }

    #[gpui_kit::test]
    fn a_new_query_result_clears_the_grid_selection(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        let first = TabularResult::new(vec![ColumnMeta::new("id")], vec![vec![CellValue::Int(1)]]);
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.apply_query_outcome(Ok(first), window, cx);
                panel
                    .table
                    .state()
                    .update(cx, |table, cx| table.set_selected_cell(0, 1, cx));
            });
        });
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.selection(cx)),
            TableSelection::Cell(0, 1)
        );

        let second = TabularResult::new(vec![ColumnMeta::new("id")], vec![vec![CellValue::Int(2)]]);
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.apply_query_outcome(Ok(second), window, cx);
            });
        });
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.selection(cx)),
            TableSelection::None
        );
    }

    #[gpui_kit::test]
    fn console_title_names_ordinal_profile_and_secondary_database(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        vcx.run_until_parked();

        // The default database matches the profile's database and is omitted.
        panel.update(vcx, |panel, _| {
            panel.profile.database = Some("postgres".to_string());
            panel.assign_active_database(Some("postgres".to_string()));
            panel.console_ordinal = 1;
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.console_title()),
            "console_1 [layout]"
        );

        // A secondary database is appended to the profile name.
        panel.update(vcx, |panel, _| {
            panel.assign_active_database(Some("analytics".to_string()));
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.console_title()),
            "console_1 [layout / analytics]"
        );

        // Higher ordinals name the nth console of the same connection.
        panel.update(vcx, |panel, _| {
            panel.console_ordinal = 2;
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.console_title()),
            "console_2 [layout / analytics]"
        );

        // Without an active database the profile name alone is used.
        panel.update(vcx, |panel, _| {
            panel.assign_active_database(None);
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.console_title()),
            "console_2 [layout]"
        );

        // A table preview console uses the table name instead of the console ordinal.
        let source = OpenedTableSource {
            connection_id: panel.read_with(vcx, |panel, _| panel.profile.id),
            database: Some("analytics".to_string()),
            schema: Some("public".to_string()),
            name: "OBOP_ORDER".to_string(),
        };
        panel.update(vcx, |panel, cx| {
            panel.set_table_source(Some(source.clone()), cx);
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.console_title()),
            "OBOP_ORDER"
        );
        panel.update(vcx, |panel, cx| {
            panel.set_active_database(Some("analytics".to_string()), cx);
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.console_title()),
            "OBOP_ORDER",
            "switching databases preserves the table tab title"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.saved_tab(cx)),
            SavedTab::Sql {
                connection_id: source.connection_id,
                ordinal: 2,
                database: Some("analytics".to_string()),
                text: String::new(),
                table_source: Some(source),
            }
        );
    }

    #[gpui_kit::test]
    fn opening_a_console_on_a_secondary_database_loads_and_completes_its_tables(
        cx: &mut TestAppContext,
    ) {
        let (panel, vcx, _counters, _ai) = build_multi_database_panel(cx);
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());

        panel.update(vcx, |panel, cx| {
            panel.set_active_database(Some("SLOT_DEV".to_string()), cx);
        });
        settle(vcx, |vcx| {
            loaded_tables_for(&connections, id, "SLOT_DEV", vcx)
        });

        // Seed the primary database's tables too; completion must not offer them.
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.database_status(id, "postgres") == ConnectionStatus::Ready
            })
        });
        connections.update(vcx, |manager, cx| {
            manager.load_tables(id, Some("postgres".to_string()), None, cx);
        });
        settle(vcx, |vcx| {
            loaded_tables_for(&connections, id, "postgres", vcx)
        });

        let active_tables = connections.read_with(vcx, |manager, _| {
            manager
                .catalog(id)
                .map(|catalog| catalog.tables_in_database("SLOT_DEV"))
                .unwrap_or_default()
        });
        assert_eq!(active_tables.len(), 1);
        assert_eq!(active_tables[0].name, "SLOT_DEV_table");

        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        focus_editor(&editor, vcx);
        vcx.update(|window, cx| window.input("SELECT * FROM ", cx));
        vcx.update(|window, cx| window.press("ctrl-space", cx));
        vcx.run_until_parked();
        let labels = editor.read_with(vcx, |editor, _| {
            editor
                .completion_menu_state()
                .items
                .iter()
                .map(|item| item.label.clone())
                .collect::<Vec<_>>()
        });
        assert!(
            labels.iter().any(|label| label == "SLOT_DEV_table"),
            "completion offers the active database's tables: {labels:?}"
        );
        assert!(
            labels.iter().all(|label| !label.contains("postgres_table")),
            "completion must exclude the primary database's tables: {labels:?}"
        );
    }

    #[gpui_kit::test]
    fn switching_to_an_already_ready_database_loads_its_tables(cx: &mut TestAppContext) {
        let (panel, vcx, counters, _ai) = build_multi_database_panel(cx);
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());

        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.status(id) == ConnectionStatus::Ready
            })
        });
        connections.update(vcx, |manager, cx| {
            manager.ensure_database_connected(id, "archive".to_string(), cx);
        });
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.database_status(id, "archive") == ConnectionStatus::Ready
            })
        });
        assert!(
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.tables(Some("archive"), None))
                    .is_none()
            }),
            "nothing loaded the archive tables before the switch"
        );

        // The session is already Ready, so no StateChanged event will fire for this switch.
        panel.update(vcx, |panel, cx| {
            panel.set_active_database(Some("archive".to_string()), cx);
        });
        settle(vcx, |vcx| {
            loaded_tables_for(&connections, id, "archive", vcx)
        });

        let tables = connections.read_with(vcx, |manager, _| {
            manager
                .catalog(id)
                .map(|catalog| catalog.tables_in_database("archive"))
                .unwrap_or_default()
        });
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].name, "archive_table");
        assert_eq!(
            counters.table_lists("archive"),
            1,
            "the switch lists the database's tables exactly once"
        );
    }

    #[gpui_kit::test]
    fn refresh_reloads_active_tables_and_disconnect_does_not_reconnect(cx: &mut TestAppContext) {
        let (panel, vcx, counters, _ai) = build_multi_database_panel(cx);
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());

        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.status(id) == ConnectionStatus::Ready
                    && manager
                        .catalog(id)
                        .and_then(|catalog| catalog.tables(Some("postgres"), None))
                        .is_some_and(|entry| entry.is_loaded())
            })
        });
        assert_eq!(counters.table_lists("postgres"), 1);

        connections.update(vcx, |manager, cx| {
            manager.refresh(id, CatalogScope::All, cx);
        });
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.status(id) == ConnectionStatus::Ready
                    && manager
                        .catalog(id)
                        .and_then(|catalog| catalog.tables(Some("postgres"), None))
                        .is_some_and(|entry| entry.is_loaded())
            })
        });
        assert_eq!(
            counters.table_lists("postgres"),
            2,
            "a catalog refresh reloads the active database's tables"
        );

        let connects_before = counters.connects();
        connections.update(vcx, |manager, cx| manager.disconnect(id, cx));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.status(id) == ConnectionStatus::Idle
            })
        });
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            vcx.run_until_parked();
        }
        assert_eq!(
            connections.read_with(vcx, |manager, _| manager.status(id)),
            ConnectionStatus::Idle,
            "disconnect must not trigger a reconnect from catalog events"
        );
        assert_eq!(
            counters.connects(),
            connects_before,
            "no new connection may be opened after a disconnect"
        );
    }

    #[gpui_kit::test]
    fn ai_schema_context_only_includes_the_active_database(cx: &mut TestAppContext) {
        let (panel, vcx, _counters, ai) = build_multi_database_panel(cx);
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());

        panel.update(vcx, |panel, cx| {
            panel.set_active_database(Some("SLOT_DEV".to_string()), cx);
        });
        settle(vcx, |vcx| {
            loaded_tables_for(&connections, id, "SLOT_DEV", vcx)
        });

        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.database_status(id, "postgres") == ConnectionStatus::Ready
            })
        });
        connections.update(vcx, |manager, cx| {
            manager.load_tables(id, Some("postgres".to_string()), None, cx);
        });
        settle(vcx, |vcx| {
            loaded_tables_for(&connections, id, "postgres", vcx)
        });
        assert!(
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .tables_in_database("postgres")
                        .iter()
                        .any(|table| table.name == "postgres_table")
                })
            }),
            "the primary database has loaded tables that must stay out of the prompt"
        );

        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| panel.toggle_ai_bar(cx));
        });
        let prompt = panel.read_with(vcx, |panel, _| panel.ai_prompt.clone());
        vcx.update(|window, cx| {
            prompt.update(cx, |prompt, cx| {
                prompt.set_value("list the tables", window, cx);
            });
        });
        panel.update(vcx, |panel, cx| {
            panel.start_ai(SqlAssistMode::Generate, cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.ai_response.is_some())
        });

        let requests = ai.sql_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].schema_context,
            vec!["public.SLOT_DEV_table".to_string()],
            "only the active database's tables belong in the AI schema context"
        );
    }

    #[gpui_kit::test]
    fn restored_console_stays_disconnected_until_activated_and_never_runs_sql(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let executed = Arc::new(Executed::default());
        let executed_for_cx = executed.clone();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            install_services(cx, executed_for_cx);
        });

        let captured: Rc<RefCell<Option<Entity<SqlPanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profile = layout_profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| {
                SqlPanel::restored(
                    profile,
                    profiles,
                    connections,
                    2,
                    Some("score_rp".to_string()),
                    "SELECT 1".to_string(),
                    None,
                    window,
                    cx,
                )
            });
            capture.borrow_mut().replace(panel.clone());
            gpui_kit::component::Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the SQL panel");
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());

        for _ in 0..10 {
            vcx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            connections.read_with(vcx, |manager, _| manager.status(id)),
            ConnectionStatus::Idle,
            "a restored console must not connect before activation"
        );
        assert_eq!(
            connections.read_with(vcx, |manager, _| manager.database_status(id, "score_rp")),
            ConnectionStatus::Idle,
            "a restored console must not open its saved database before activation"
        );
        assert_eq!(
            connections.read_with(vcx, |manager, _| manager.lease_count(id)),
            1
        );
        assert!(executed.statements().is_empty());
        assert_eq!(panel.read_with(vcx, |panel, _| panel.console_ordinal), 2);
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_database().map(str::to_string)),
            Some("score_rp".to_string())
        );
        assert!(panel.read_with(vcx, |panel, _| panel.pending_query.is_none()));
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.editor.read(cx).value().to_string()),
            "SELECT 1"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.saved_tab(cx)),
            SavedTab::Sql {
                connection_id: id,
                ordinal: 2,
                database: Some("score_rp".to_string()),
                text: "SELECT 1".to_string(),
                table_source: None,
            }
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.set_active(true, window, cx));
        });
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.database_status(id, "score_rp") == ConnectionStatus::Ready
            })
        });
        assert_eq!(
            connections.read_with(vcx, |manager, _| manager.database_status(id, "score_rp")),
            ConnectionStatus::Ready,
            "activating a restored console opens its saved database"
        );
        for _ in 0..10 {
            vcx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            executed.statements().is_empty(),
            "restoring and connecting a console must never execute SQL"
        );
        assert!(panel.read_with(vcx, |panel, _| panel.pending_query.is_none()));
    }

    #[gpui_kit::test]
    fn run_proposed_sql_waits_for_ready_and_enforces_read_only_guardrail(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let executed = Arc::new(Executed::default());
        let executed_for_cx = executed.clone();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            install_services(cx, executed_for_cx);
        });

        let captured: Rc<RefCell<Option<Entity<SqlPanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let mut profile = layout_profile();
            profile.read_only = true;
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| {
                SqlPanel::restored(
                    profile,
                    profiles,
                    connections,
                    1,
                    None,
                    String::new(),
                    None,
                    window,
                    cx,
                )
            });
            capture.borrow_mut().replace(panel.clone());
            gpui_kit::component::Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the SQL panel");

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_proposed_sql("DELETE FROM characters".to_string(), window, cx);
            });
        });
        assert!(panel.read_with(vcx, |panel, _| { panel.pending_proposed_query.is_some() }));
        assert!(
            panel.read_with(vcx, |panel, _| panel.notice.is_none()),
            "the queued statement must not run before Ready"
        );
        assert!(executed.statements().is_empty());

        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        for _ in 0..10 {
            vcx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            executed.statements().is_empty(),
            "read-only writes proposed while connecting must still be blocked"
        );
        let notice = panel
            .read_with(vcx, |panel, _| {
                panel.notice.as_ref().map(|notice| notice.text.clone())
            })
            .expect("read-only rejection notice");
        assert!(notice.contains("read-only"), "{notice}");
        assert!(panel.read_with(vcx, |panel, _| { panel.pending_proposed_query.is_none() }));
    }

    #[test]
    fn export_formats_have_distinct_default_names() {
        assert_eq!(ExportFormat::Csv.file_name(), "query.csv");
        assert_eq!(ExportFormat::Json.file_name(), "query.json");
    }

    #[test]
    fn csv_export_writes_a_bom_and_rows() {
        let result = TabularResult::new(
            vec![ColumnMeta::new("id"), ColumnMeta::new("name")],
            vec![vec![CellValue::Int(1), CellValue::text("Ayşe")]],
        );
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("query.csv");

        write_export(&path, ExportFormat::Csv, &result).expect("csv export");
        let bytes = std::fs::read(&path).expect("read csv");
        assert_eq!(&bytes[..3], &[0xEF, 0xBB, 0xBF]);
        assert_eq!(
            String::from_utf8(bytes[3..].to_vec()).unwrap(),
            "id,name\r\n1,Ayşe\r\n"
        );
    }

    #[test]
    fn json_export_writes_an_array_of_objects() {
        let result = TabularResult::new(vec![ColumnMeta::new("id")], vec![vec![CellValue::Int(7)]]);
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("query.json");

        write_export(&path, ExportFormat::Json, &result).expect("json export");
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read json")).unwrap();
        assert_eq!(parsed, serde_json::json!([{ "id": 7 }]));
    }

    #[test]
    fn run_status_is_idle_by_default() {
        let status = RunStatus::Idle;
        assert_eq!(status, RunStatus::Idle);
        assert_ne!(status, RunStatus::Cancelled);
    }

    #[gpui_kit::test]
    fn typing_a_referenced_table_loads_its_columns_for_completion(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());

        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        settle(vcx, |vcx| {
            loaded_tables_for(&connections, id, "postgres", vcx)
        });

        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        focus_editor(&editor, vcx);
        vcx.update(|window, cx| window.input("SELECT * FROM dbo.OBOP_ORDER ORDER BY ID", cx));

        let order = TableRef {
            schema: Some("dbo".to_string()),
            name: "OBOP_ORDER".to_string(),
            kind: "table".to_string(),
            row_estimate: None,
        };
        let key = TableKey::from_ref(Some("postgres".to_string()), &order);
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.columns(&key))
                    .is_some_and(crate::connections::Loadable::is_loaded)
            })
        });
        assert!(
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| {
                        catalog
                            .columns(&key)
                            .and_then(crate::connections::Loadable::data)
                    })
                    .is_some_and(|columns| columns.iter().any(|column| column.name == "ORDER_NUM"))
            }),
            "typing a statement that references dbo.OBOP_ORDER loads its columns"
        );

        vcx.update(|window, cx| window.press("escape", cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press("ctrl-space", cx));
        vcx.run_until_parked();
        let items = editor.read_with(vcx, |editor, _| {
            editor
                .completion_menu_state()
                .items
                .iter()
                .map(|item| item.label.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            items.first().map(String::as_str),
            Some("ID"),
            "the referenced table's ID column is the top completion candidate: {items:?}"
        );
    }

    #[gpui_kit::test]
    fn result_toolbar_buttons_enable_and_disable_with_edits(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed);
        install_editable_result(&panel, vcx);
        vcx.update(|window, cx| {
            window.activate_window();
            window.render_frame(cx);
        });

        let toolbar = vcx
            .debug_bounds("sql-result-toolbar")
            .expect("result toolbar renders above the grid");
        assert!(
            toolbar.size.height >= px(28.) && toolbar.size.height <= px(32.),
            "result toolbar should be roughly 30px tall: {:?}",
            toolbar.size.height
        );
        assert!(button_disabled(vcx, "sql-revert-edits"));
        assert!(button_disabled(vcx, "sql-dml-preview"));
        assert!(button_disabled(vcx, "sql-submit-edits"));
        assert!(button_disabled(vcx, "sql-set-null"));
        assert!(button_disabled(vcx, "sql-copy-cell"));

        select_grid_cell(&panel, vcx, 0, 2);
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(button_enabled(vcx, "sql-set-null"));
        assert!(button_enabled(vcx, "sql-copy-cell"));

        click_id(vcx, "sql-set-null");
        let edits = table_edits(&panel, vcx);
        assert_eq!(edits.get(0, 1), Some(&EditValue::Null));
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(button_enabled(vcx, "sql-revert-edits"));
        assert!(button_enabled(vcx, "sql-dml-preview"));
        assert!(button_enabled(vcx, "sql-submit-edits"));
        assert!(vcx.debug_bounds("sql-edit-count").is_some());

        select_grid_cell(&panel, vcx, 0, 3);
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(button_disabled(vcx, "sql-set-null"));
        assert!(button_enabled(vcx, "sql-copy-cell"));
    }

    #[gpui_kit::test]
    fn escape_cancels_the_cell_editor_without_cancelling_a_running_query(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed);
        install_editable_result(&panel, vcx);
        vcx.update(|window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.double_click(table_cell_id(0, 2), cx);
        });
        vcx.run_until_parked();
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.active_editor_cell(cx)),
            Some((0, 1))
        );

        // Simulate a query becoming active while the editor is already open.
        let token = kestrel_core::CancellationToken::new();
        panel.update(vcx, |panel, cx| {
            panel.running = Some((token.clone(), Task::ready(())));
            panel.status = RunStatus::Running {
                started: std::time::Instant::now(),
            };
            panel.table.set_query_running(true, cx);
            cx.notify();
        });
        vcx.update(|window, cx| window.input("Zed", cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press("escape", cx));
        vcx.run_until_parked();

        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.active_editor_cell(cx)),
            None
        );
        assert!(
            panel.read_with(vcx, |panel, cx| panel.table.edits(cx).is_empty()),
            "Escape cancels the inline edit instead of recording it"
        );
        assert!(
            !token.is_cancelled(),
            "Escape while editing a cell must not fire CancelQuery"
        );
        assert!(panel.read_with(vcx, |panel, _| panel.running.is_some()));
    }

    #[gpui_kit::test]
    fn running_query_blocks_editing_and_submitting(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        install_editable_result(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });
        assert_eq!(table_edits(&panel, vcx).count(), 1);

        let token = kestrel_core::CancellationToken::new();
        panel.update(vcx, |panel, cx| {
            panel.running = Some((token.clone(), Task::ready(())));
            panel.status = RunStatus::Running {
                started: std::time::Instant::now(),
            };
            panel.table.set_query_running(true, cx);
            cx.notify();
        });
        vcx.update(|window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.double_click(table_cell_id(1, 2), cx);
        });
        vcx.run_until_parked();

        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.active_editor_cell(cx)),
            None,
            "double-click must not start inline editing while a query runs"
        );
        let direct_error = vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.table.start_cell_edit(0, 1, window, cx)
            })
        });
        assert!(
            direct_error
                .as_ref()
                .is_err_and(|message| message.contains("running query")),
            "delegate must reject inline editing while a query runs: {direct_error:?}"
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.on_set_cell_null(&super::SetCellNull, window, cx);
            });
        });
        assert_eq!(
            table_edits(&panel, vcx).count(),
            1,
            "Set NULL must be blocked while a query runs"
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.open_dml_preview_for_edits(false, window, cx);
            });
        });
        assert!(
            vcx.update(|window, cx| !window.has_active_dialog(cx)),
            "DML Preview must be blocked while a query runs"
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.execute_submit(false, window, cx);
            });
        });
        vcx.run_until_parked();
        assert!(executed.applied().is_empty());
        assert_eq!(table_edits(&panel, vcx).count(), 1);

        vcx.update(|window, cx| window.render_frame(cx));
        assert!(button_disabled(vcx, "sql-submit-edits"));
        assert!(button_disabled(vcx, "sql-dml-preview"));
        assert!(button_disabled(vcx, "sql-revert-edits"));
        assert!(button_disabled(vcx, "sql-set-null"));
    }

    #[gpui_kit::test]
    fn stale_submit_completion_does_not_corrupt_a_newer_result(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed);
        install_editable_result(&panel, vcx);
        let stale_generation = panel.read_with(vcx, |panel, _| panel.result_generation);

        let mut newer = editable_result();
        newer.rows[0][1] = CellValue::text("NEWER");
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.apply_query_outcome(Ok(newer), window, cx);
            });
        });
        let current_generation = panel.read_with(vcx, |panel, _| panel.result_generation);
        assert!(
            current_generation > stale_generation,
            "a new result must advance the result generation"
        );

        panel.update(vcx, |panel, cx| {
            panel.table.set_submitting(true, cx);
            panel.finish_submit(
                Ok(EditOutcome {
                    rows: vec![vec![CellValue::text("STALE")]],
                }),
                vec![(0, vec![1])],
                1,
                stale_generation,
                cx,
            );
        });
        vcx.run_until_parked();

        assert!(
            panel.read_with(vcx, |panel, cx| !panel.table.is_submitting(cx)),
            "a stale completion still clears the submitting flag"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel.last_result.as_ref().expect("result").rows[0][1].clone()
            }),
            CellValue::text("NEWER"),
            "stale read-back must not overwrite the newer result metadata"
        );
        assert_eq!(
            table_cell_value(&panel, vcx, 0, 1),
            Some(CellValue::text("NEWER")),
            "stale read-back must not overwrite the newer table result"
        );
    }

    #[gpui_kit::test]
    fn writable_prod_submit_requires_preview_confirmation(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let mut profile = layout_profile();
        profile.environment = Environment::Prod;
        profile.read_only = false;
        let (panel, vcx, _ai) = build_panel_with_profile_ai(cx, profile, executed.clone());
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        install_editable_result(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(button_enabled(vcx, "sql-submit-edits"));

        click_id(vcx, "sql-submit-edits");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.debug_bounds("dml-preview-dialog").is_some(),
            "writable production submit opens the DML Preview dialog"
        );
        assert!(
            executed.applied().is_empty(),
            "no SQL may be submitted before the production confirmation is ticked"
        );
        assert!(button_disabled(vcx, "dml-preview-submit"));

        click_id(vcx, "dml-preview-prod-confirm");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(button_enabled(vcx, "dml-preview-submit"));

        click_id(vcx, "dml-preview-submit");
        settle(vcx, |vcx| {
            !executed.applied().is_empty()
                && panel.read_with(vcx, |panel, cx| {
                    !panel.table.is_submitting(cx) && panel.table.pending_edit_count(cx) == 0
                })
        });
        assert_eq!(executed.applied().len(), 1);
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel.notice.as_ref().map(|notice| notice.text.clone())
            }),
            Some("Submitted 1 change".to_string())
        );
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("dml-preview-dialog").is_none());
    }

    #[gpui_kit::test]
    fn submit_writes_readback_into_both_results_and_clears_edits(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_edit_behaviour(EditBehaviour::Readback(vec![vec![CellValue::text(
            "READBACK",
        )]]));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        install_editable_result(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });

        click_id(vcx, "sql-submit-edits");
        settle(vcx, |vcx| {
            !executed.applied().is_empty()
                && panel.read_with(vcx, |panel, cx| !panel.table.is_submitting(cx))
        });

        let applied = executed.applied();
        assert_eq!(applied.len(), 1);
        let batch = &applied[0].batch;
        assert_eq!(batch.target.schema, "public");
        assert_eq!(batch.target.table, "users");
        assert_eq!(batch.rows.len(), 1);
        assert_eq!(batch.rows[0].key, vec![CellValue::Int(1)]);
        assert_eq!(batch.rows[0].cells.len(), 1);
        assert_eq!(batch.rows[0].cells[0].col, 1);
        assert_eq!(batch.rows[0].cells[0].old, CellValue::text("Alice"));
        assert_eq!(batch.rows[0].cells[0].new, EditValue::Null);
        assert!(!batch.read_only);

        assert!(table_edits(&panel, vcx).is_empty());
        assert_eq!(
            table_cell_value(&panel, vcx, 0, 1),
            Some(CellValue::text("READBACK"))
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel.last_result.as_ref().expect("result").rows[0][1].clone()
            }),
            CellValue::text("READBACK")
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel.notice.as_ref().map(|notice| notice.text.clone())
            }),
            Some("Submitted 1 change".to_string())
        );
    }

    #[gpui_kit::test]
    fn edit_conflict_keeps_edits_and_selects_the_conflicting_row(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_edit_behaviour(EditBehaviour::Conflict { row: 1, matched: 0 });
        let (panel, vcx) = ready_panel(cx, executed.clone());
        install_editable_result(&panel, vcx);
        panel.update(vcx, |panel, cx| {
            panel.table.state().update(cx, |table, cx| {
                table.set_selected_cell(0, 2, cx);
            });
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
            panel.table.state().update(cx, |table, cx| {
                table.set_selected_cell(1, 2, cx);
            });
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });
        vcx.run_until_parked();

        click_id(vcx, "sql-submit-edits");
        settle(vcx, |vcx| {
            !executed.applied().is_empty()
                && panel.read_with(vcx, |panel, cx| !panel.table.is_submitting(cx))
        });

        let edits = table_edits(&panel, vcx);
        assert_eq!(edits.count(), 2, "a conflict keeps every pending edit");
        assert_eq!(edits.get(0, 1), Some(&EditValue::Null));
        assert_eq!(edits.get(1, 1), Some(&EditValue::Null));
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.selection(cx)),
            TableSelection::Row(1)
        );
        let notice = panel
            .read_with(vcx, |panel, _| panel.notice.clone())
            .expect("conflict notice");
        assert!(notice.is_error);
        assert!(
            notice
                .text
                .contains("Row 2 changed concurrently or no longer exists"),
            "{:?}",
            notice.text
        );
    }

    #[gpui_kit::test]
    fn commit_unknown_keeps_edits_and_warns_to_rerun(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_edit_behaviour(EditBehaviour::CommitUnknown);
        let (panel, vcx) = ready_panel(cx, executed.clone());
        install_editable_result(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });

        click_id(vcx, "sql-submit-edits");
        settle(vcx, |vcx| {
            !executed.applied().is_empty()
                && panel.read_with(vcx, |panel, cx| !panel.table.is_submitting(cx))
        });

        assert_eq!(table_edits(&panel, vcx).count(), 1);
        let notice = panel
            .read_with(vcx, |panel, _| panel.notice.clone())
            .expect("commit unknown notice");
        assert!(notice.is_error);
        assert!(notice.text.contains("re-run the query"));
    }

    #[gpui_kit::test]
    fn submit_targets_the_original_database_after_switching_the_console(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_query_result(editable_result());
        let (panel, vcx) = build_panel_with(cx, executed.clone());
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        panel.update(vcx, |panel, cx| {
            panel.set_active_database(Some("score_rp".to_string()), cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.active_database() == Some("score_rp")
                    && panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql("SELECT * FROM users".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.last_result.is_some() && panel.running.is_none()
            })
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_database.clone()),
            Some("score_rp".to_string())
        );

        panel.update(vcx, |panel, cx| {
            panel.set_active_database(None, cx);
        });
        vcx.run_until_parked();
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_database().map(str::to_string)),
            None
        );

        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });
        click_id(vcx, "sql-submit-edits");
        settle(vcx, |vcx| {
            !executed.applied().is_empty()
                && panel.read_with(vcx, |panel, cx| !panel.table.is_submitting(cx))
        });

        let applied = executed.applied();
        assert_eq!(applied.len(), 1);
        assert_eq!(
            applied[0].database.as_deref(),
            Some("score_rp"),
            "submit must target the database the query ran on"
        );
    }

    #[gpui_kit::test]
    fn running_another_query_with_pending_edits_requires_confirmation(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        install_editable_result(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql("SELECT 2".to_string(), window, cx);
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.update(|window, cx| window.has_active_dialog(cx)),
            "pending edits require a discard confirmation dialog"
        );
        assert!(
            executed.statements().is_empty(),
            "the new query must wait for confirmation"
        );

        click_id(vcx, "sql-discard-edits-run");
        settle(vcx, |vcx| {
            !executed.statements().is_empty()
                && panel.read_with(vcx, |panel, cx| {
                    panel.running.is_none() && panel.table.pending_edit_count(cx) == 0
                })
        });
        assert_eq!(executed.statements()[0].sql, "SELECT 2");
        assert!(table_edits(&panel, vcx).is_empty());
    }

    #[gpui_kit::test]
    fn provider_errors_keep_edits_and_show_the_error(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_edit_behaviour(EditBehaviour::Error("server rejected update".to_string()));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        install_editable_result(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });

        click_id(vcx, "sql-submit-edits");
        settle(vcx, |vcx| {
            !executed.applied().is_empty()
                && panel.read_with(vcx, |panel, cx| !panel.table.is_submitting(cx))
        });

        assert_eq!(table_edits(&panel, vcx).count(), 1);
        let notice = panel
            .read_with(vcx, |panel, _| panel.notice.clone())
            .expect("provider error notice");
        assert!(notice.is_error);
        assert!(notice.text.contains("server rejected update"));
    }

    #[gpui_kit::test]
    fn validation_error_keeps_edits_and_is_not_submitted(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        install_editable_result(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 3);
        vcx.update(|window, cx| {
            window.activate_window();
            window.render_frame(cx);
            panel.update(cx, |panel, cx| {
                panel
                    .table
                    .start_cell_edit(0, 2, window, cx)
                    .expect("score cell is editable");
            });
        });
        vcx.run_until_parked();
        // Clear the selected numeric text; an empty string is invalid for an integer column.
        vcx.update(|window, cx| window.press("backspace", cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press("enter", cx));
        vcx.run_until_parked();
        let edits = table_edits(&panel, vcx);
        assert_eq!(edits.get(0, 2), Some(&EditValue::Text(Arc::from(""))));
        assert_eq!(edits.count(), 1);

        click_id(vcx, "sql-submit-edits");
        vcx.run_until_parked();
        assert!(executed.applied().is_empty());
        assert_eq!(table_edits(&panel, vcx).count(), 1);
        let notice = panel
            .read_with(vcx, |panel, _| panel.notice.clone())
            .expect("validation error notice");
        assert!(notice.is_error);
        assert!(notice.text.contains("empty string"));
    }

    #[gpui_kit::test]
    fn switch_profile_to_read_only_cancels_editor_and_clears_edits(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed);
        install_editable_result(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel
                    .table
                    .start_cell_edit(1, 1, window, cx)
                    .expect("edit starts");
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.active_editor_cell(cx)),
            Some((1, 1))
        );

        let mut read_only = panel.read_with(vcx, |panel, _| panel.profile().clone());
        read_only.read_only = true;
        panel.update(vcx, |panel, cx| {
            panel.set_profile(read_only, cx);
        });
        vcx.run_until_parked();

        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.active_editor_cell(cx)),
            None
        );
        assert!(table_edits(&panel, vcx).is_empty());
        assert!(panel.read_with(vcx, |panel, _| panel.is_read_only()));
    }

    #[gpui_kit::test]
    fn endpoint_changes_clear_pending_edits_and_mark_results_unavailable(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed);

        assert_endpoint_change_invalidates_editing(&panel, vcx, |profile| {
            profile.host = "changed-host.internal".to_string();
        });
        assert_endpoint_change_invalidates_editing(&panel, vcx, |profile| {
            profile.port = Some(5433);
        });
        assert_endpoint_change_invalidates_editing(&panel, vcx, |profile| {
            profile.auth = AuthMethod::Credentials {
                username: "different-user".to_string(),
                secret_key: SecretKey::for_profile(profile.id),
            };
        });
    }

    #[gpui_kit::test]
    fn preview_switching_to_writable_prod_rechecks_confirmation_at_submit(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        install_editable_result(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });
        vcx.update(|window, cx| window.render_frame(cx));

        // The preview was opened while the connection was non-production.
        click_id(vcx, "sql-dml-preview");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("dml-preview-dialog").is_some());
        assert!(button_enabled(vcx, "dml-preview-submit"));
        assert!(
            vcx.update(|window, _| window.try_find("dml-preview-prod-confirm").is_none()),
            "a non-production preview does not ask for production confirmation"
        );

        // Switch the profile to writable production while the dialog is still open.
        let mut prod = panel.read_with(vcx, |panel, _| panel.profile().clone());
        prod.environment = Environment::Prod;
        prod.read_only = false;
        panel.update(vcx, |panel, cx| {
            panel.set_profile(prod, cx);
        });

        // The already-open dialog did not obtain production confirmation; submitting it must
        // refuse and open the production-confirmed dialog instead.
        click_id(vcx, "dml-preview-submit");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            executed.applied().is_empty(),
            "unconfirmed production submit must not execute"
        );
        assert!(
            vcx.update(|window, _| window.try_find("dml-preview-prod-confirm").is_some()),
            "a production confirmation dialog must replace the direct submit"
        );
        assert!(button_disabled(vcx, "dml-preview-submit"));

        click_id(vcx, "dml-preview-prod-confirm");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(button_enabled(vcx, "dml-preview-submit"));
        click_id(vcx, "dml-preview-submit");
        settle(vcx, |vcx| {
            !executed.applied().is_empty()
                && panel.read_with(vcx, |panel, cx| !panel.table.is_submitting(cx))
        });
        assert_eq!(executed.applied().len(), 1);
    }

    #[gpui_kit::test]
    fn writable_queries_request_edit_target_resolution(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql("SELECT 1".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            !executed.statements().is_empty()
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        assert!(executed.statements()[0].resolve_edit_target);
    }

    #[gpui_kit::test]
    fn read_only_queries_do_not_request_edit_target_resolution(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let mut profile = layout_profile();
        profile.read_only = true;
        let (panel, vcx, _ai) = build_panel_with_profile_ai(cx, profile, executed.clone());
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        assert!(panel.read_with(vcx, |panel, _| panel.is_read_only()));
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql("SELECT 1".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            !executed.statements().is_empty()
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        assert!(!executed.statements()[0].resolve_edit_target);
    }

    #[gpui_kit::test]
    fn explain_tab_strip_is_on_demand_and_closing_plan_hides_it(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_explain_behaviour(ExplainBehaviour::Plan(sample_plan(ExplainMode::Estimated)));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        vcx.update(|window, cx| window.render_frame(cx));

        assert!(panel.read_with(vcx, |panel, _| panel.plan_view.is_none()));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Results
        );
        assert!(
            vcx.debug_bounds("sql-result-tabs").is_none(),
            "the bottom tab strip must be hidden until the first Explain"
        );
        assert!(vcx.debug_bounds("sql-result-toolbar").is_some());
        assert!(vcx.debug_bounds("sql-explain").is_some());

        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        set_editor_sql_and_selection(&editor, vcx, "SELECT * FROM orders", 2..2);
        trigger_explain(&panel, vcx, ExplainMode::Estimated);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.plan_view.is_some()
            })
        });

        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Plan
        );
        assert!(matches!(
            panel.read_with(vcx, |panel, _| panel.status.clone()),
            RunStatus::Explained {
                mode: ExplainMode::Estimated,
                ..
            }
        ));
        let requests = executed.explained();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].sql, "SELECT * FROM orders");
        assert_eq!(requests[0].mode, ExplainMode::Estimated);
        assert!(!requests[0].read_only);
        assert_eq!(
            requests[0].database,
            panel.read_with(vcx, |panel, _| panel.active_database().map(str::to_string))
        );

        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("sql-result-tabs").is_some());
        assert!(vcx.debug_bounds("plan-view").is_some());
        assert!(
            vcx.debug_bounds("sql-result-toolbar").is_none(),
            "the Results pane must not render while the Plan tab is active"
        );
        assert!(button_enabled(vcx, "sql-explain"));

        click_id(vcx, "sql-tab-results");
        vcx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Results
        );
        assert!(vcx.debug_bounds("sql-result-toolbar").is_some());
        assert!(vcx.debug_bounds("plan-view").is_none());
        assert!(panel.read_with(vcx, |panel, _| panel.plan_view.is_some()));

        click_id(vcx, "sql-tab-plan");
        vcx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Plan
        );
        assert!(vcx.debug_bounds("plan-view").is_some());

        click_id(vcx, "sql-tab-plan-close");
        assert!(panel.read_with(vcx, |panel, _| panel.plan_view.is_none()));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Results
        );
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("sql-result-tabs").is_none());
        assert!(vcx.debug_bounds("sql-result-toolbar").is_some());
    }

    #[gpui_kit::test]
    fn running_a_normal_query_switches_back_to_results(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_explain_behaviour(ExplainBehaviour::Plan(sample_plan(ExplainMode::Estimated)));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        set_editor_sql_and_selection(&editor, vcx, "SELECT 1", 2..2);
        trigger_explain(&panel, vcx, ExplainMode::Estimated);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.plan_view.is_some()
            })
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Plan
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql("SELECT 2".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.running.is_none())
                && executed.statements().len() == 1
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Results
        );
        assert!(panel.read_with(vcx, |panel, _| panel.plan_view.is_some()));
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("sql-result-tabs").is_some());
        assert!(vcx.debug_bounds("sql-result-toolbar").is_some());
        assert!(vcx.debug_bounds("plan-view").is_none());
    }

    #[gpui_kit::test]
    fn explain_sends_the_same_caret_resolved_target_sql_as_play(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_explain_behaviour(ExplainBehaviour::Plan(sample_plan(ExplainMode::Estimated)));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT 1;\n\nSELECT * FROM a WHERE id IN (SELECT id FROM b);";
        let caret = sql.find("SELECT id FROM b").unwrap() + 4;
        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        focus_editor(&editor, vcx);

        press_ctrl_enter(vcx);
        settle(vcx, |vcx| {
            !executed.statements().is_empty()
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        let played = executed.statements()[0].sql.clone();
        assert_eq!(played, "SELECT id FROM b");

        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        trigger_explain(&panel, vcx, ExplainMode::Estimated);
        settle(vcx, |vcx| {
            !executed.explained().is_empty()
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        let requests = executed.explained();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].sql, played,
            "Explain must target the same statement/subquery as Play at the same caret"
        );
        assert_eq!(
            editor_text_and_caret(&editor, vcx).0,
            sql,
            "Explain must not modify the editor buffer"
        );
    }

    #[gpui_kit::test]
    fn explain_leaves_pending_edits_and_last_result_untouched(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_explain_behaviour(ExplainBehaviour::Plan(sample_plan(ExplainMode::Estimated)));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        install_editable_result(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });
        vcx.run_until_parked();
        let generation_before = panel.read_with(vcx, |panel, _| panel.result_generation);
        let last_result_before = panel.read_with(vcx, |panel, _| {
            panel.last_result.as_ref().expect("result").rows[0][1].clone()
        });
        assert_eq!(table_edits(&panel, vcx).count(), 1);

        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        set_editor_sql_and_selection(&editor, vcx, "SELECT * FROM users", 2..2);
        trigger_explain(&panel, vcx, ExplainMode::Estimated);
        assert!(
            !vcx.update(|window, cx| window.has_active_dialog(cx)),
            "Explain must not prompt to discard pending edits"
        );
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.plan_view.is_some()
            })
        });

        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_generation),
            generation_before,
            "Explain must not advance the result generation"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel.last_result.as_ref().expect("result").rows[0][1].clone()
            }),
            last_result_before
        );
        let edits = table_edits(&panel, vcx);
        assert_eq!(edits.count(), 1, "pending edits must survive Explain");
        assert_eq!(edits.get(0, 1), Some(&EditValue::Null));
    }

    #[gpui_kit::test]
    fn explain_analyze_on_writable_dml_requires_confirmation_and_rechecks_permissions(
        cx: &mut TestAppContext,
    ) {
        let executed = Arc::new(Executed::default());
        executed.set_explain_behaviour(ExplainBehaviour::Plan(sample_plan(ExplainMode::Actual)));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        set_editor_sql_and_selection(&editor, vcx, "UPDATE users SET name = 'bob'", 2..2);

        trigger_explain(&panel, vcx, ExplainMode::Actual);
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.update(|window, cx| window.has_active_dialog(cx)),
            "non-read-only DML actual plan must require confirmation"
        );
        assert!(vcx.debug_bounds("sql-explain-dialog").is_some());
        assert!(
            executed.explained().is_empty(),
            "no explain request may run before confirmation"
        );

        // Switch to read-only while the dialog is open; confirming must re-check and refuse.
        let mut read_only = panel.read_with(vcx, |panel, _| panel.profile().clone());
        read_only.read_only = true;
        panel.update(vcx, |panel, cx| panel.set_profile(read_only, cx));
        click_id(vcx, "sql-explain-confirm");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.notice.is_some())
        });
        assert!(
            executed.explained().is_empty(),
            "read-only connection must reject a write actual plan on confirm"
        );
        let notice = panel
            .read_with(vcx, |panel, _| panel.notice.clone())
            .expect("read-only notice");
        assert!(notice.is_error);
        assert!(notice.text.contains("read-only"), "{}", notice.text);

        // Return to writable dev and open the confirmation again.
        let mut dev = panel.read_with(vcx, |panel, _| panel.profile().clone());
        dev.read_only = false;
        dev.environment = Environment::Dev;
        panel.update(vcx, |panel, cx| panel.set_profile(dev, cx));
        trigger_explain(&panel, vcx, ExplainMode::Actual);
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));

        // Switching to writable production while the dialog is open invalidates the dev consent.
        let mut prod = panel.read_with(vcx, |panel, _| panel.profile().clone());
        prod.environment = Environment::Prod;
        prod.read_only = false;
        panel.update(vcx, |panel, cx| panel.set_profile(prod, cx));
        click_id(vcx, "sql-explain-confirm");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            executed.explained().is_empty(),
            "stale dev confirmation must not execute on writable production"
        );
        assert!(
            vcx.update(|window, cx| window.has_active_dialog(cx)),
            "a fresh production confirmation dialog must open"
        );
        assert!(vcx.debug_bounds("sql-explain-dialog").is_some());

        click_id(vcx, "sql-explain-confirm");
        settle(vcx, |vcx| {
            !executed.explained().is_empty()
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        let requests = executed.explained();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].sql, "UPDATE users SET name = 'bob'");
        assert_eq!(requests[0].mode, ExplainMode::Actual);
        assert!(!requests[0].read_only);
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Plan
        );
    }

    #[gpui_kit::test]
    fn explain_analyze_on_read_only_select_runs_without_confirmation(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_explain_behaviour(ExplainBehaviour::Plan(sample_plan(ExplainMode::Actual)));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        set_editor_sql_and_selection(&editor, vcx, "SELECT * FROM orders", 2..2);

        trigger_explain(&panel, vcx, ExplainMode::Actual);
        assert!(
            !vcx.update(|window, cx| window.has_active_dialog(cx)),
            "read-only SELECT actual plan does not need a confirmation"
        );
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.plan_view.is_some()
            })
        });
        let requests = executed.explained();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].mode, ExplainMode::Actual);
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Plan
        );
    }

    #[gpui_kit::test]
    fn cancel_works_on_in_flight_explain_and_failure_keeps_results_tab(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_explain_behaviour(ExplainBehaviour::WaitForCancel);
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        set_editor_sql_and_selection(&editor, vcx, "SELECT pg_sleep(10)", 2..2);

        trigger_explain(&panel, vcx, ExplainMode::Estimated);
        settle(vcx, |_| !executed.explained().is_empty());
        assert!(panel.read_with(vcx, |panel, _| panel.running.is_some()));
        assert!(matches!(
            panel.read_with(vcx, |panel, _| panel.status.clone()),
            RunStatus::Running { .. }
        ));
        vcx.update(|window, cx| window.render_frame(cx));
        click_id(vcx, "sql-cancel");
        assert!(panel.read_with(vcx, |panel, _| panel.running.is_none()));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.status.clone()),
            RunStatus::Cancelled
        );
        let token = executed.explained()[0]
            .cancel
            .clone()
            .expect("explain request carries a cancellation token");
        assert!(
            token.is_cancelled(),
            "cancelling an in-flight Explain must cancel its token"
        );
        assert!(panel.read_with(vcx, |panel, _| panel.plan_view.is_none()));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Results
        );

        executed.set_explain_behaviour(ExplainBehaviour::Error(
            "SHOWPLAN permission is required".to_string(),
        ));
        trigger_explain(&panel, vcx, ExplainMode::Estimated);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && matches!(panel.status, RunStatus::Error(_))
            })
        });
        match panel.read_with(vcx, |panel, _| panel.status.clone()) {
            RunStatus::Error(message) => {
                assert!(message.contains("SHOWPLAN permission"), "{message}")
            }
            other => panic!("expected error status, got {other:?}"),
        }
        assert!(
            panel.read_with(vcx, |panel, _| panel.plan_view.is_none()),
            "a failed Explain must not create a plan view"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Results,
            "a failed Explain must keep the current tab"
        );
    }

    #[gpui_kit::test]
    fn plan_tab_focuses_plan_view_and_close_restores_editor_focus(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_explain_behaviour(ExplainBehaviour::Plan(sample_plan(ExplainMode::Estimated)));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        vcx.update(|window, cx| {
            window.activate_window();
            window.render_frame(cx);
        });
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        set_editor_sql_and_selection(&editor, vcx, "SELECT * FROM orders", 2..2);
        trigger_explain(&panel, vcx, ExplainMode::Estimated);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.plan_view.is_some()
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));
        let plan_view = panel.read_with(vcx, |panel, _| {
            panel.plan_view.clone().expect("plan view created")
        });
        assert!(
            vcx.update(|window, cx| plan_view.read(cx).has_focus(window, cx)),
            "opening the Plan tab should focus the plan view"
        );

        click_id(vcx, "sql-tab-results");
        click_id(vcx, "sql-tab-plan");
        assert!(
            vcx.update(|window, cx| plan_view.read(cx).has_focus(window, cx)),
            "switching to the Plan tab should focus the plan view"
        );

        click_id(vcx, "sql-tab-plan-close");
        assert!(
            vcx.update(|window, cx| editor.read(cx).focus_handle(cx).is_focused(window)),
            "closing the Plan tab while it has focus should return focus to the editor"
        );
    }

    #[gpui_kit::test]
    fn explain_analyze_confirmation_cancels_when_endpoint_changes(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_explain_behaviour(ExplainBehaviour::Plan(sample_plan(ExplainMode::Actual)));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        set_editor_sql_and_selection(&editor, vcx, "UPDATE users SET name = 'bob'", 2..2);

        let original_profile = panel.read_with(vcx, |panel, _| panel.profile().clone());
        let original_database =
            panel.read_with(vcx, |panel, _| panel.active_database().map(str::to_string));

        type ProfileMutation = fn(&mut ConnectionProfile);
        let mutations: [(&str, ProfileMutation); 4] = [
            ("host", |profile| {
                profile.host = "other.example".to_string();
            }),
            ("port", |profile| {
                profile.port = Some(1434);
            }),
            ("database", |profile| {
                profile.database = Some("other_db".to_string());
            }),
            ("auth", |profile| {
                profile.auth = AuthMethod::WindowsAuth;
            }),
        ];

        for (label, mutate) in mutations {
            trigger_explain(&panel, vcx, ExplainMode::Actual);
            vcx.update(|window, cx| window.render_frame(cx));
            assert!(
                vcx.update(|window, cx| window.has_active_dialog(cx)),
                "expected confirmation dialog for {label}"
            );
            let mut changed = panel.read_with(vcx, |panel, _| panel.profile().clone());
            mutate(&mut changed);
            panel.update(vcx, |panel, cx| panel.set_profile(changed, cx));
            click_id(vcx, "sql-explain-confirm");
            vcx.run_until_parked();
            assert!(
                executed.explained().is_empty(),
                "changing {label} while the dialog is open must cancel the plan"
            );
            let notice = panel
                .read_with(vcx, |panel, _| panel.notice.clone())
                .expect("cancellation notice");
            assert!(notice.is_error, "{label}: {}", notice.text);
            assert!(
                notice.text.contains("cancelled"),
                "{label}: {}",
                notice.text
            );

            panel.update(vcx, |panel, cx| {
                panel.set_profile(original_profile.clone(), cx);
                panel.set_active_database(original_database.clone(), cx);
                panel.notice = None;
            });
            vcx.run_until_parked();
            settle(vcx, |vcx| {
                panel.read_with(vcx, |panel, cx| {
                    panel.session_status(cx) == ConnectionStatus::Ready
                })
            });
        }
    }

    #[gpui_kit::test]
    fn alt_f1_prefers_the_selected_object_name_over_the_caret(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT dbo.OBOP_ORDER FROM dbo.OTHER";
        let select_start = sql.find("dbo.OBOP_ORDER").unwrap() - 1;
        let select_end = select_start + 1 + "dbo.OBOP_ORDER".len();
        vcx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.set_value(sql, window, cx);
                editor.set_selections(vec![(select_start..select_end, true)], cx);
            });
        });
        vcx.run_until_parked();
        focus_editor(&editor, vcx);
        press_alt_f1(vcx);
        settle(vcx, |_| !executed.described().is_empty());

        let described = executed.described();
        assert_eq!(described.len(), 1);
        assert_eq!(
            described[0].name, "dbo.OBOP_ORDER",
            "a valid selection must win over the identifier under the caret"
        );
    }

    #[gpui_kit::test]
    fn alt_f1_extracts_the_identifier_at_the_caret_and_reports_invalid_positions(
        cx: &mut TestAppContext,
    ) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());

        let string_sql = "SELECT 'dbo.OBOP_ORDER'";
        let string_caret = string_sql.find("OBOP").unwrap() + 2;
        set_editor_sql_and_selection(&editor, vcx, string_sql, string_caret..string_caret);
        focus_editor(&editor, vcx);
        press_alt_f1(vcx);
        assert!(executed.described().is_empty());
        assert!(panel.read_with(vcx, |panel, _| panel.info_view.is_none()));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.notice.clone().map(|n| n.text)),
            Some(format!(
                "Place the caret on a table or view name and press {}",
                shortcuts::label(shortcuts::SHOW_OBJECT_INFO)
            ))
        );

        let empty_sql = "SELECT   1";
        set_editor_sql_and_selection(&editor, vcx, empty_sql, 7..7);
        focus_editor(&editor, vcx);
        press_alt_f1(vcx);
        assert!(executed.described().is_empty());
        assert!(panel.read_with(vcx, |panel, _| panel.info_view.is_none()));

        let sql = "SELECT * FROM dbo.OBOP_ORDER WHERE ID = 1";
        let caret = sql.find("OBOP_ORDER").unwrap() + 4;
        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        focus_editor(&editor, vcx);
        press_alt_f1(vcx);
        settle(vcx, |_| !executed.described().is_empty());
        let described = executed.described();
        assert_eq!(described.len(), 1);
        assert_eq!(described[0].name, "dbo.OBOP_ORDER");
    }

    #[gpui_kit::test]
    fn alt_f1_opens_info_without_plan_and_closing_hides_the_tab_strip(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT * FROM dbo.OBOP_ORDER";
        let caret = sql.find("OBOP_ORDER").unwrap() + 2;
        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        focus_editor(&editor, vcx);
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("sql-result-tabs").is_none());

        press_alt_f1(vcx);
        settle(vcx, |vcx| {
            executed.described().len() == 1
                && executed.describe_completions() == 1
                && matches!(
                    object_info_state(&panel, vcx),
                    Some(ObjectInfoState::Ready(_))
                )
        });
        assert!(
            vcx.update(|window, cx| editor.read(cx).focus_handle(cx).is_focused(window)),
            "Alt+F1 must keep focus in the SQL editor"
        );
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(panel.read_with(vcx, |panel, _| panel.plan_view.is_none()));
        assert!(panel.read_with(vcx, |panel, _| panel.info_view.is_some()));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Info
        );
        assert!(vcx.debug_bounds("sql-result-tabs").is_some());
        assert!(vcx.debug_bounds("sql-tab-info").is_some());
        assert!(vcx.debug_bounds("sql-tab-plan").is_none());
        assert!(vcx.debug_bounds("object-info-view").is_some());
        assert!(vcx.debug_bounds("object-info-header").is_some());
        assert!(vcx.debug_bounds("plan-view").is_none());

        click_id(vcx, "sql-tab-info-close");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(panel.read_with(vcx, |panel, _| panel.info_view.is_none()));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Results
        );
        assert!(vcx.debug_bounds("sql-result-tabs").is_none());
        assert!(vcx.debug_bounds("object-info-view").is_none());
        assert!(vcx.debug_bounds("sql-result-toolbar").is_some());

        press_alt_f1(vcx);
        settle(vcx, |vcx| {
            matches!(
                object_info_state(&panel, vcx),
                Some(ObjectInfoState::Ready(_))
            )
        });
        vcx.update(|window, cx| window.press("escape", cx));
        vcx.run_until_parked();
        assert!(
            panel.read_with(vcx, |panel, _| panel.info_view.is_none()),
            "Escape closes Info when no selection or running query handled it"
        );
    }

    #[gpui_kit::test]
    fn escape_cancels_a_running_query_before_closing_info(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT * FROM dbo.OBOP_ORDER";
        let caret = sql.find("OBOP_ORDER").unwrap();
        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        focus_editor(&editor, vcx);
        press_alt_f1(vcx);
        settle(vcx, |vcx| {
            matches!(
                object_info_state(&panel, vcx),
                Some(ObjectInfoState::Ready(_))
            )
        });
        let token = CancellationToken::new();
        panel.update(vcx, |panel, cx| {
            panel.running = Some((token.clone(), Task::ready(())));
            panel.status = RunStatus::Running {
                started: std::time::Instant::now(),
            };
            panel.table.set_query_running(true, cx);
            cx.notify();
        });
        vcx.update(|window, cx| {
            window.activate_window();
            window.render_frame(cx);
            window.press("escape", cx);
        });
        vcx.run_until_parked();
        assert!(token.is_cancelled());
        assert!(panel.read_with(vcx, |panel, _| panel.info_view.is_some()));

        vcx.update(|window, cx| window.press("escape", cx));
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |panel, _| panel.info_view.is_none()));
    }

    #[gpui_kit::test]
    fn alt_f1_preserves_the_last_result_and_pending_edits(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        install_editable_result(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.pending_edit_count(cx)),
            1
        );

        let last_result_before = panel.read_with(vcx, |panel, _| panel.last_result.clone());
        let generation_before = panel.read_with(vcx, |panel, _| panel.result_generation);
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT * FROM dbo.OBOP_ORDER";
        let caret = sql.find("OBOP_ORDER").unwrap();
        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        focus_editor(&editor, vcx);
        press_alt_f1(vcx);
        settle(vcx, |vcx| {
            matches!(
                object_info_state(&panel, vcx),
                Some(ObjectInfoState::Ready(_))
            )
        });

        assert!(Arc::ptr_eq(
            &last_result_before.expect("result before Alt+F1"),
            &panel
                .read_with(vcx, |panel, _| panel.last_result.clone())
                .expect("result after Alt+F1"),
        ));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_generation),
            generation_before
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.pending_edit_count(cx)),
            1
        );
        assert_eq!(
            table_cell_value(&panel, vcx, 0, 1),
            Some(CellValue::Null),
            "the pending edit must remain in the result table"
        );
        assert!(panel.read_with(vcx, |panel, _| panel.info_view.is_some()));
    }

    #[gpui_kit::test]
    fn stale_describe_reply_is_ignored_after_a_newer_alt_f1(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let release = Arc::new(tokio::sync::Notify::new());
        executed.set_describe_response(
            "dbo.SLOW",
            DescribeResponse::Wait(release.clone(), sample_object_details_for("dbo", "SLOW")),
        );
        executed.set_describe_response(
            "dbo.FAST",
            DescribeResponse::Details(sample_object_details_for("dbo", "FAST")),
        );
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());

        let slow_sql = "SELECT * FROM dbo.SLOW";
        let slow_caret = slow_sql.find("SLOW").unwrap();
        set_editor_sql_and_selection(&editor, vcx, slow_sql, slow_caret..slow_caret);
        focus_editor(&editor, vcx);
        press_alt_f1(vcx);
        settle(vcx, |_| executed.described().len() == 1);
        let generation_after_slow = panel.read_with(vcx, |panel, _| panel.info_generation);

        let fast_sql = "SELECT * FROM dbo.FAST";
        let fast_caret = fast_sql.find("FAST").unwrap();
        set_editor_sql_and_selection(&editor, vcx, fast_sql, fast_caret..fast_caret);
        focus_editor(&editor, vcx);
        press_alt_f1(vcx);
        settle(vcx, |vcx| {
            executed.described().len() == 2
                && executed.describe_completions() == 1
                && matches!(
                    object_info_state(&panel, vcx),
                    Some(ObjectInfoState::Ready(_))
                )
        });
        assert!(panel.read_with(vcx, |panel, _| panel.info_generation) > generation_after_slow);
        match object_info_state(&panel, vcx) {
            Some(ObjectInfoState::Ready(details)) => assert_eq!(details.name, "FAST"),
            other => panic!("expected FAST details, got {other:?}"),
        }

        release.notify_one();
        settle(vcx, |_| executed.describe_completions() == 2);
        match object_info_state(&panel, vcx) {
            Some(ObjectInfoState::Ready(details)) => {
                assert_eq!(details.name, "FAST", "the older slow reply must be dropped")
            }
            other => panic!("expected FAST details after stale reply, got {other:?}"),
        }
    }

    #[gpui_kit::test]
    fn switching_database_closes_info_and_drops_inflight_alt_f1(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let release = Arc::new(tokio::sync::Notify::new());
        executed.set_describe_response(
            "dbo.SLOW",
            DescribeResponse::Wait(release.clone(), sample_object_details_for("dbo", "SLOW")),
        );
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT * FROM dbo.SLOW";
        let caret = sql.find("SLOW").unwrap();
        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        focus_editor(&editor, vcx);
        press_alt_f1(vcx);
        settle(vcx, |_| executed.described().len() == 1);
        assert!(panel.read_with(vcx, |panel, _| panel.info_view.is_some()));
        let generation_before = panel.read_with(vcx, |panel, _| panel.info_generation);

        panel.update(vcx, |panel, cx| {
            panel.set_active_database(Some("score_rp".to_string()), cx);
        });
        vcx.run_until_parked();
        panel.read_with(vcx, |panel, _| {
            assert!(
                panel.info_view.is_none(),
                "info view from the previous database must close"
            );
            assert!(panel.info_generation > generation_before);
            assert_eq!(panel.result_tab, ResultTab::Results);
        });

        release.notify_one();
        settle(vcx, |_| executed.describe_completions() == 1);
        assert!(panel.read_with(vcx, |panel, _| panel.info_view.is_none()));
    }

    #[gpui_kit::test]
    fn alt_f1_shows_provider_errors_in_the_info_tab(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_describe_response(
            "dbo.MISSING",
            DescribeResponse::Error("Object not found: dbo.MISSING".to_string()),
        );
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT * FROM dbo.MISSING";
        let caret = sql.find("MISSING").unwrap();
        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        focus_editor(&editor, vcx);
        press_alt_f1(vcx);
        settle(vcx, |vcx| {
            executed.describe_completions() == 1
                && matches!(
                    object_info_state(&panel, vcx),
                    Some(ObjectInfoState::Error { .. })
                )
        });
        match object_info_state(&panel, vcx) {
            Some(ObjectInfoState::Error { name, message }) => {
                assert_eq!(name, "dbo.MISSING");
                assert!(
                    message.contains("Object not found: dbo.MISSING"),
                    "unexpected error message: {message}"
                );
            }
            other => panic!("expected error state, got {other:?}"),
        }
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("object-info-error").is_some());
    }

    #[gpui_kit::test]
    fn clicking_a_related_table_link_inspects_that_table(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "SELECT * FROM dbo.OBOP_ORDER";
        let caret = sql.find("OBOP_ORDER").unwrap();
        set_editor_sql_and_selection(&editor, vcx, sql, caret..caret);
        focus_editor(&editor, vcx);
        press_alt_f1(vcx);
        settle(vcx, |vcx| {
            executed.described().len() == 1
                && executed.describe_completions() == 1
                && matches!(
                    object_info_state(&panel, vcx),
                    Some(ObjectInfoState::Ready(_))
                )
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("object-info-fk-ref-0").is_some());
        assert!(
            vcx.debug_bounds("object-info-referenced-by-link-0")
                .is_some()
        );
        vcx.update(|window, cx| {
            window.scroll(
                "object-info-scroll",
                ScrollDelta::Pixels(point(px(0.), px(-400.))),
                cx,
            );
        });
        vcx.update(|window, cx| window.render_frame(cx));

        vcx.update(|window, cx| window.click(("object-info-fk-ref", 0usize), cx));
        vcx.run_until_parked();
        settle(vcx, |vcx| {
            executed.described().len() == 2
                && executed.describe_completions() == 2
                && matches!(
                    object_info_state(&panel, vcx),
                    Some(ObjectInfoState::Ready(_))
                )
        });
        assert_eq!(executed.described()[1].name, "\"dbo\".\"ORG\"");

        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| {
            window.scroll(
                "object-info-scroll",
                ScrollDelta::Pixels(point(px(0.), px(-400.))),
                cx,
            );
        });
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click(("object-info-referenced-by-link", 0usize), cx));
        vcx.run_until_parked();
        settle(vcx, |vcx| {
            executed.described().len() == 3
                && executed.describe_completions() == 3
                && matches!(
                    object_info_state(&panel, vcx),
                    Some(ObjectInfoState::Ready(_))
                )
        });
        assert_eq!(executed.described()[2].name, "\"dbo\".\"OBOP_LINE\"");
    }

    fn prod_profile(read_only: bool) -> ConnectionProfile {
        let mut profile = layout_profile();
        profile.environment = Environment::Prod;
        profile.read_only = read_only;
        profile
    }

    fn ready_panel_with_profile(
        cx: &mut TestAppContext,
        profile: ConnectionProfile,
        executed: Arc<Executed>,
    ) -> (Entity<SqlPanel>, &mut VisualTestContext) {
        let (panel, vcx, _ai) = build_panel_with_profile_ai(cx, profile, executed);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        (panel, vcx)
    }

    fn run_editor_query(editor: &Entity<EditorState>, vcx: &mut VisualTestContext, sql: &str) {
        set_editor_sql_and_selection(editor, vcx, sql, 2..2);
        focus_editor(editor, vcx);
        press_ctrl_enter(vcx);
        vcx.update(|window, cx| window.render_frame(cx));
    }

    #[gpui_kit::test]
    fn prod_write_requires_confirmation_and_executes_captured_sql_once(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel_with_profile(cx, prod_profile(false), executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "UPDATE users SET name = 'bob' WHERE id = 1";

        run_editor_query(&editor, vcx, sql);
        assert!(
            vcx.debug_bounds("prod-query-confirm-dialog").is_some(),
            "writable production writes must open the confirmation dialog"
        );
        assert!(executed.statements().is_empty());
        assert!(button_disabled(vcx, "prod-query-execute"));

        // Editing the buffer while the dialog is open must not change the confirmed statement.
        set_editor_sql_and_selection(&editor, vcx, "SELECT * FROM users", 2..2);
        click_id(vcx, "prod-query-confirm");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(button_enabled(vcx, "prod-query-execute"));

        click_id(vcx, "prod-query-execute");
        settle(vcx, |vcx| {
            executed.statements().len() == 1
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_none());
        let statements = executed.statements();
        assert_eq!(statements.len(), 1);
        assert_eq!(statements[0].sql, sql);
    }

    #[gpui_kit::test]
    fn prod_write_cancel_executes_nothing(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel_with_profile(cx, prod_profile(false), executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());

        run_editor_query(&editor, vcx, "DELETE FROM users WHERE id = 1");
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        click_id(vcx, "prod-query-cancel");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_none());
        assert!(executed.statements().is_empty());
    }

    #[gpui_kit::test]
    fn prod_truncate_requires_confirmation_and_shows_high_risk_warning(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel_with_profile(cx, prod_profile(false), executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "TRUNCATE TABLE orders";

        run_editor_query(&editor, vcx, sql);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        assert!(
            vcx.debug_bounds("prod-query-high-risk").is_some(),
            "TRUNCATE must render the extra danger warning"
        );
        assert!(executed.statements().is_empty());

        click_id(vcx, "prod-query-confirm");
        click_id(vcx, "prod-query-execute");
        settle(vcx, |vcx| {
            executed.statements().len() == 1
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        assert_eq!(executed.statements()[0].sql, sql);
    }

    #[gpui_kit::test]
    fn prod_read_only_select_runs_without_confirmation(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel_with_profile(cx, prod_profile(false), executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());

        run_editor_query(&editor, vcx, "SELECT * FROM users");
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_none());
        settle(vcx, |vcx| {
            executed.statements().len() == 1
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        assert_eq!(executed.statements()[0].sql, "SELECT * FROM users");
    }

    #[gpui_kit::test]
    fn dev_and_test_writes_execute_without_confirmation(cx: &mut TestAppContext) {
        for (environment, sql) in [
            (
                Environment::Dev,
                "UPDATE users SET name = 'dev' WHERE id = 1",
            ),
            (Environment::Test, "TRUNCATE TABLE orders"),
        ] {
            let executed = Arc::new(Executed::default());
            let mut profile = layout_profile();
            profile.environment = environment;
            profile.read_only = false;
            let (panel, vcx) = ready_panel_with_profile(cx, profile, executed.clone());
            let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());

            run_editor_query(&editor, vcx, sql);
            assert!(
                !vcx.update(|window, cx| window.has_active_dialog(cx)),
                "{environment:?} writes must not open a confirmation dialog"
            );
            settle(vcx, |vcx| {
                executed.statements().len() == 1
                    && panel.read_with(vcx, |panel, _| panel.running.is_none())
            });
            assert_eq!(executed.statements()[0].sql, sql);
        }
    }

    #[gpui_kit::test]
    fn prod_read_only_write_is_blocked_without_execute_confirmation(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel_with_profile(cx, prod_profile(true), executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());

        run_editor_query(&editor, vcx, "UPDATE users SET name = 'bob' WHERE id = 1");
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_none());
        assert!(executed.statements().is_empty());
        let notice = panel
            .read_with(vcx, |panel, _| panel.notice.clone())
            .expect("read-only notice");
        assert!(notice.is_error);
        assert!(notice.text.contains("read-only"), "{}", notice.text);
    }

    #[gpui_kit::test]
    fn prod_query_confirmation_cancels_when_endpoint_or_database_changes(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel_with_profile(cx, prod_profile(false), executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let original_profile = panel.read_with(vcx, |panel, _| panel.profile().clone());
        let original_database =
            panel.read_with(vcx, |panel, _| panel.active_database().map(str::to_string));
        let sql = "UPDATE users SET name = 'bob' WHERE id = 1";

        type ProfileMutation = fn(&mut ConnectionProfile);
        let mutations: [(&str, ProfileMutation); 4] = [
            ("host", |profile| {
                profile.host = "other.example".to_string();
            }),
            ("port", |profile| {
                profile.port = Some(1434);
            }),
            ("database", |profile| {
                profile.database = Some("other_db".to_string());
            }),
            ("auth", |profile| {
                profile.auth = AuthMethod::WindowsAuth;
            }),
        ];

        for (label, mutate) in mutations {
            run_editor_query(&editor, vcx, sql);
            assert!(
                vcx.debug_bounds("prod-query-confirm-dialog").is_some(),
                "expected confirmation dialog for {label}"
            );
            let mut changed = panel.read_with(vcx, |panel, _| panel.profile().clone());
            mutate(&mut changed);
            panel.update(vcx, |panel, cx| panel.set_profile(changed, cx));
            vcx.run_until_parked();

            click_id(vcx, "prod-query-confirm");
            click_id(vcx, "prod-query-execute");
            vcx.run_until_parked();
            assert!(
                executed.statements().is_empty(),
                "changing {label} while the dialog is open must abort execution"
            );
            let notice = panel
                .read_with(vcx, |panel, _| panel.notice.clone())
                .expect("cancellation notice");
            assert!(notice.is_error, "{label}: {}", notice.text);
            assert!(
                notice.text.contains("cancelled"),
                "{label}: {}",
                notice.text
            );

            panel.update(vcx, |panel, cx| {
                panel.set_profile(original_profile.clone(), cx);
                panel.set_active_database(original_database.clone(), cx);
                panel.notice = None;
            });
            vcx.run_until_parked();
            settle(vcx, |vcx| {
                panel.read_with(vcx, |panel, cx| {
                    panel.session_status(cx) == ConnectionStatus::Ready
                })
            });
        }

        run_editor_query(&editor, vcx, sql);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        panel.update(vcx, |panel, cx| {
            panel.set_active_database(Some("score_rp".to_string()), cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        click_id(vcx, "prod-query-confirm");
        click_id(vcx, "prod-query-execute");
        vcx.run_until_parked();
        assert!(
            executed.statements().is_empty(),
            "switching the active database must abort production execution"
        );
        let notice = panel
            .read_with(vcx, |panel, _| panel.notice.clone())
            .expect("database change notice");
        assert!(notice.is_error);
        assert!(notice.text.contains("cancelled"), "{}", notice.text);
    }

    #[gpui_kit::test]
    fn prod_confirmation_keeps_pending_edits_until_confirmed(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel_with_profile(cx, prod_profile(false), executed.clone());
        install_editable_result(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("nullable cell");
        });
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let sql = "UPDATE users SET name = 'bob' WHERE id = 1";

        run_editor_query(&editor, vcx, sql);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.pending_edit_count(cx)),
            1
        );
        assert!(executed.statements().is_empty());

        click_id(vcx, "prod-query-cancel");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_none());
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.pending_edit_count(cx)),
            1,
            "cancelling the production confirmation must not discard pending edits"
        );
        assert!(executed.statements().is_empty());

        run_editor_query(&editor, vcx, sql);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        click_id(vcx, "prod-query-confirm");
        click_id(vcx, "prod-query-execute");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.update(|window, cx| window.has_active_dialog(cx)),
            "pending edits still require the discard confirmation"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.pending_edit_count(cx)),
            1
        );
        assert!(executed.statements().is_empty());

        click_id(vcx, "sql-discard-edits-run");
        settle(vcx, |vcx| {
            executed.statements().len() == 1
                && panel.read_with(vcx, |panel, cx| {
                    panel.running.is_none() && panel.table.pending_edit_count(cx) == 0
                })
        });
        assert_eq!(executed.statements()[0].sql, sql);
        assert!(table_edits(&panel, vcx).is_empty());
    }

    #[gpui_kit::test]
    fn multi_result_tabs_keep_each_query_and_close_back_to_neighbour(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        executed.set_query_result(TabularResult::new(
            vec![ColumnMeta::new("first")],
            vec![vec![CellValue::text("one")]],
        ));
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql("SELECT 'one' AS first".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.result_tabs.len() == 1
            })
        });
        // Pin the first result so the next single-query batch keeps it alongside the new tab.
        panel.update(vcx, |panel, cx| {
            panel.result_tabs[0].pinned = true;
            cx.notify();
        });

        executed.set_query_result(TabularResult::new(
            vec![ColumnMeta::new("second")],
            vec![vec![CellValue::text("two")], vec![CellValue::text("three")]],
        ));
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql("SELECT 'two' AS second".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.result_tabs.len() == 2
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));

        assert!(vcx.debug_bounds("sql-result-tabs").is_some());
        assert!(vcx.debug_bounds("sql-tab-result-1").is_some());
        assert!(vcx.debug_bounds("sql-tab-result-2").is_some());
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel
                    .result_tabs
                    .iter()
                    .map(|tab| tab.title.clone())
                    .collect::<Vec<_>>()
            }),
            vec!["Result 1".to_string(), "Result 2".to_string()]
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel
                    .result_tabs
                    .iter()
                    .map(|tab| tab.view.sql.clone())
                    .collect::<Vec<_>>()
            }),
            vec![
                "SELECT 'one' AS first".to_string(),
                "SELECT 'two' AS second".to_string()
            ]
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_result_tab_id),
            Some(2)
        );
        assert_eq!(
            table_cell_value(&panel, vcx, 0, 0),
            Some(CellValue::text("two"))
        );

        // Switching back to Result 1 restores its own columns and rows.
        vcx.update(|window, cx| window.click("sql-tab-result-1", cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_result_tab_id),
            Some(1)
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel.last_result.as_ref().expect("result").columns[0]
                    .name
                    .clone()
            }),
            "first"
        );
        assert_eq!(
            table_cell_value(&panel, vcx, 0, 0),
            Some(CellValue::text("one"))
        );

        // Closing the active Result 2 falls back to its neighbour Result 1.
        vcx.update(|window, cx| window.click("sql-tab-result-2", cx));
        vcx.run_until_parked();
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_result_tab_id),
            Some(2)
        );
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click("sql-tab-result-close-2", cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel
                    .result_tabs
                    .iter()
                    .map(|tab| tab.title.clone())
                    .collect::<Vec<_>>()
            }),
            vec!["Result 1".to_string()]
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_result_tab_id),
            Some(1)
        );
        assert_eq!(
            table_cell_value(&panel, vcx, 0, 0),
            Some(CellValue::text("one"))
        );
        assert!(vcx.debug_bounds("sql-tab-result-2").is_none());
        assert!(vcx.debug_bounds("sql-tab-result-1").is_some());
    }

    #[gpui_kit::test]
    fn selecting_two_blank_line_separated_statements_runs_both_with_distinct_result_tabs(
        cx: &mut TestAppContext,
    ) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let first_sql = "SELECT * FROM a";
        let second_sql = "SELECT * FROM b";
        executed.set_query_result_for_sql(
            first_sql,
            TabularResult::new(
                vec![ColumnMeta::new("a_col")],
                vec![vec![CellValue::text("from_a")]],
            ),
        );
        executed.set_query_result_for_sql(
            second_sql,
            TabularResult::new(
                vec![ColumnMeta::new("b_col")],
                vec![vec![CellValue::text("from_b")]],
            ),
        );

        let sql = format!("{first_sql}\n\n{second_sql}");
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        set_editor_sql_and_selection(&editor, vcx, &sql, 0..sql.len());
        focus_editor(&editor, vcx);
        press_ctrl_enter(vcx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.result_tabs.len() == 2
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));

        let statements: Vec<String> = executed
            .statements()
            .into_iter()
            .map(|statement| statement.sql)
            .collect();
        assert_eq!(
            statements,
            vec![first_sql.to_string(), second_sql.to_string()]
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel
                    .result_tabs
                    .iter()
                    .map(|tab| tab.title.clone())
                    .collect::<Vec<_>>()
            }),
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel
                    .result_tabs
                    .iter()
                    .map(|tab| tab.view.sql.clone())
                    .collect::<Vec<_>>()
            }),
            vec![first_sql.to_string(), second_sql.to_string()]
        );
        assert!(
            panel.read_with(vcx, |panel, _| {
                panel.result_tabs[0].view.table.state().entity_id()
                    != panel.result_tabs[1].view.table.state().entity_id()
            }),
            "each result tab must own its own ResultTable state"
        );
        assert!(vcx.debug_bounds("sql-tab-result-1").is_some());
        assert!(vcx.debug_bounds("sql-tab-result-2").is_some());
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_result_tab_id),
            Some(2)
        );
        assert_eq!(
            table_cell_value(&panel, vcx, 0, 0),
            Some(CellValue::text("from_b"))
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel.last_result.as_ref().expect("result").columns[0]
                    .name
                    .clone()
            }),
            "b_col"
        );

        // Switching to Result 1 displays its own table, not Result 2's.
        vcx.update(|window, cx| window.click("sql-tab-result-1", cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_result_tab_id),
            Some(1)
        );
        assert_eq!(
            table_cell_value(&panel, vcx, 0, 0),
            Some(CellValue::text("from_a"))
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel.last_result.as_ref().expect("result").columns[0]
                    .name
                    .clone()
            }),
            "a_col"
        );

        // Switching back to Result 2 restores its distinct data.
        vcx.update(|window, cx| window.click("sql-tab-result-2", cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            table_cell_value(&panel, vcx, 0, 0),
            Some(CellValue::text("from_b"))
        );
    }

    #[gpui_kit::test]
    fn closing_every_result_tab_returns_to_the_empty_state(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        for (index, (sql, value)) in [("SELECT 1", "one"), ("SELECT 2", "two")]
            .into_iter()
            .enumerate()
        {
            let expected_tabs = index + 1;
            executed.set_query_result(TabularResult::new(
                vec![ColumnMeta::new("value")],
                vec![vec![CellValue::text(value)]],
            ));
            vcx.update(|window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.run_sql(sql.to_string(), window, cx);
                });
            });
            settle(vcx, |vcx| {
                panel.read_with(vcx, |panel, _| {
                    panel.running.is_none() && panel.result_tabs.len() == expected_tabs
                })
            });
            if index == 0 {
                // Pin the first result so the second single-query batch keeps both tabs.
                panel.update(vcx, |panel, cx| {
                    panel.result_tabs[0].pinned = true;
                    cx.notify();
                });
            }
        }
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("sql-result-tabs").is_some());
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_result_tab_id),
            Some(2)
        );

        // Closing a background tab keeps the active Result 2 visible.
        vcx.update(|window, cx| window.click("sql-tab-result-close-1", cx));
        vcx.run_until_parked();
        assert_eq!(panel.read_with(vcx, |panel, _| panel.result_tabs.len()), 1);
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_result_tab_id),
            Some(2)
        );
        assert_eq!(
            table_cell_value(&panel, vcx, 0, 0),
            Some(CellValue::text("two"))
        );

        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click("sql-tab-result-close-2", cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(panel.read_with(vcx, |panel, _| panel.result_tabs.is_empty()));
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_result_tab_id),
            None
        );
        assert!(panel.read_with(vcx, |panel, _| panel.last_result.is_none()));
        assert!(panel.read_with(vcx, |panel, _| panel.result_database.is_none()));
        assert!(table_cell_value(&panel, vcx, 0, 0).is_none());
        assert!(vcx.debug_bounds("sql-result-tabs").is_some());
        assert!(vcx.debug_bounds("sql-result-tab-output").is_some());
        assert!(vcx.debug_bounds("sql-tab-result-1").is_none());
        assert!(vcx.debug_bounds("sql-tab-result-2").is_none());
        assert!(vcx.debug_bounds("sql-result-toolbar").is_some());
    }

    #[gpui_kit::test]
    fn single_query_reuses_unpinned_tab_and_uses_table_title(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let sql = "SELECT * FROM dbo.users";

        for rows in [1usize, 2] {
            executed.set_query_result_for_sql(
                sql,
                TabularResult::new(
                    vec![ColumnMeta::new("ID")],
                    (0..rows)
                        .map(|index| vec![CellValue::Int(index as i64)])
                        .collect(),
                ),
            );
            vcx.update(|window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.run_sql(sql.to_string(), window, cx);
                });
            });
            settle(vcx, |vcx| {
                panel.read_with(vcx, |panel, _| {
                    panel.running.is_none() && panel.result_tabs.len() == 1
                })
            });
            panel.read_with(vcx, |panel, _| {
                let tab = &panel.result_tabs[0];
                assert_eq!(tab.title, "dbo.users", "tab must be titled by table");
                assert_eq!(tab.view.rows, rows, "tab must show the latest result");
                assert!(!tab.pinned);
            });
        }
        assert_eq!(
            panel.read_with(vcx, |panel, _| {
                panel
                    .result_tabs
                    .iter()
                    .filter(|tab| tab.title.starts_with("Result "))
                    .count()
            }),
            0,
            "reused tab must not pile up fallback Result titles"
        );
        let tab_id = panel.read_with(vcx, |panel, _| panel.result_tabs[0].id);
        assert!(
            tab_id > 1,
            "replacement appends a fresh tab after dropping old"
        );
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("sql-result-tabs").is_some());
        assert!(vcx.debug_bounds("sql-result-tab-output").is_some());
    }

    #[gpui_kit::test]
    fn pinned_result_tab_survives_a_new_query_batch(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let first_sql = "SELECT * FROM dbo.users";
        let second_sql = "SELECT * FROM dbo.user_types";
        for (sql, column, value) in [
            (first_sql, "user_col", "user"),
            (second_sql, "type_col", "type"),
        ] {
            executed.set_query_result_for_sql(
                sql,
                TabularResult::new(
                    vec![ColumnMeta::new(column)],
                    vec![vec![CellValue::text(value)]],
                ),
            );
        }

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(first_sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.result_tabs.len() == 1
            })
        });
        let first_id = panel.read_with(vcx, |panel, _| panel.result_tabs[0].id);
        vcx.update(|window, cx| window.render_frame(cx));
        let pin_selector = format!("sql-result-tab-pin-{first_id}");
        vcx.update(|window, cx| {
            window.render_frame(cx);
            window.click(pin_selector, cx);
        });
        vcx.run_until_parked();
        panel.read_with(vcx, |panel, _| {
            assert!(panel.result_tabs[0].pinned, "pin button must toggle pinned");
            assert_eq!(panel.active_result_tab_id, Some(first_id));
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(second_sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.result_tabs.len() == 2
            })
        });
        panel.read_with(vcx, |panel, _| {
            let titles: Vec<&str> = panel
                .result_tabs
                .iter()
                .map(|tab| tab.title.as_str())
                .collect();
            assert_eq!(titles, vec!["dbo.users", "dbo.user_types"]);
            assert!(panel.result_tabs[0].pinned);
            assert_eq!(panel.result_tabs[0].id, first_id);
            assert!(!panel.result_tabs[1].pinned);
        });
    }

    #[gpui_kit::test]
    fn multi_statement_batch_opens_each_tab_and_next_single_query_replaces_unpinned(
        cx: &mut TestAppContext,
    ) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let first_sql = "SELECT * FROM dbo.users";
        let second_sql = "SELECT * FROM dbo.user_types";
        let third_sql = "SELECT * FROM dbo.user_roles";
        for (sql, value) in [
            (first_sql, "user"),
            (second_sql, "type"),
            (third_sql, "role"),
        ] {
            executed.set_query_result_for_sql(
                sql,
                TabularResult::new(
                    vec![ColumnMeta::new("value")],
                    vec![vec![CellValue::text(value)]],
                ),
            );
        }

        let batch = format!("{first_sql}\n\n{second_sql}");
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(batch, window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.result_tabs.len() == 2
            })
        });
        panel.read_with(vcx, |panel, _| {
            let titles: Vec<&str> = panel
                .result_tabs
                .iter()
                .map(|tab| tab.title.as_str())
                .collect();
            assert_eq!(titles, vec!["dbo.users", "dbo.user_types"]);
            assert_eq!(panel.result_tabs[0].view.sql, first_sql);
            assert_eq!(panel.result_tabs[1].view.sql, second_sql);
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(third_sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.result_tabs.len() == 1
            })
        });
        panel.read_with(vcx, |panel, _| {
            let tab = &panel.result_tabs[0];
            assert_eq!(tab.title, "dbo.user_roles");
            assert_eq!(tab.view.sql, third_sql);
            assert!(!tab.pinned);
            assert_eq!(panel.active_result_tab_id, Some(tab.id));
        });
    }

    #[gpui_kit::test]
    fn output_tab_records_queries_errors_and_clear_empties_the_log(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let ok_sql = "SELECT * FROM dbo.users";
        let bad_sql = "SELECT * FROM dbo.MISSING_TABLE";
        executed.set_query_result_for_sql(
            ok_sql,
            TabularResult::new(
                vec![ColumnMeta::new("ID")],
                vec![vec![CellValue::Int(1)], vec![CellValue::Int(2)]],
            ),
        );
        executed.set_query_error_for_sql(bad_sql, "relation \"dbo.MISSING_TABLE\" does not exist");

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(ok_sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.output_log.len() == 1
            })
        });
        panel.read_with(vcx, |panel, _| {
            let entry = &panel.output_log[0];
            assert_eq!(entry.id, 1);
            assert_eq!(entry.sql, ok_sql);
            assert!(matches!(
                &entry.status,
                OutputLogStatus::Success { rows: 2, .. }
            ));
            assert_eq!(entry.database, panel.result_database.clone());
            assert_eq!(panel.result_tabs.len(), 1);
            assert_eq!(panel.result_tabs[0].title, "dbo.users");
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(bad_sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.output_log.len() == 2
            })
        });
        panel.read_with(vcx, |panel, _| {
            let entry = &panel.output_log[1];
            assert_eq!(entry.id, 2);
            assert_eq!(entry.sql, bad_sql);
            match &entry.status {
                OutputLogStatus::Error(message) => {
                    assert!(message.contains("MISSING_TABLE"), "{message}")
                }
                other => panic!("expected error status, got {other:?}"),
            }
            assert_eq!(
                panel.result_tabs.len(),
                1,
                "a failed statement must not replace existing result tabs"
            );
        });

        vcx.update(|window, cx| window.render_frame(cx));
        click_id(vcx, "sql-result-tab-output");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("sql-output-pane").is_some());
        assert!(vcx.debug_bounds("sql-output-log").is_some());
        assert!(vcx.debug_bounds("sql-output-entry-1").is_some());
        assert!(vcx.debug_bounds("sql-output-entry-2").is_some());
        assert!(vcx.debug_bounds("sql-output-clear").is_some());
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tab),
            ResultTab::Output
        );

        click_id(vcx, "sql-output-clear");
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(panel.read_with(vcx, |panel, _| panel.output_log.is_empty()));
        assert!(vcx.debug_bounds("sql-output-entry-1").is_none());
        assert!(vcx.debug_bounds("sql-output-entry-2").is_none());
        assert!(vcx.debug_bounds("sql-output-pane").is_some());
        assert!(button_disabled(vcx, "sql-output-clear"));
    }

    #[test]
    fn output_success_summary_formats_dml_and_transaction_commands() {
        assert_eq!(
            super::format_output_success_summary("SELECT * FROM users", 12, None, true, 14),
            "12 rows · 14 ms"
        );
        assert_eq!(
            super::format_output_success_summary(
                "INSERT INTO \"ADM_permissions\" VALUES (1)",
                0,
                Some(4),
                false,
                25,
            ),
            "4 rows affected · 25 ms"
        );
        assert_eq!(
            super::format_output_success_summary(
                "UPDATE users SET active = true WHERE id = 1",
                0,
                Some(1),
                false,
                9,
            ),
            "1 row affected · 9 ms"
        );
        assert_eq!(
            super::format_output_success_summary("-- tx start\nBEGIN;", 0, Some(0), false, 78),
            "OK · 78 ms"
        );
        assert_eq!(
            super::format_output_success_summary("COMMIT", 0, Some(0), false, 20),
            "OK · 20 ms"
        );
    }

    #[gpui_kit::test]
    fn non_tabular_dml_script_does_not_open_empty_result_tabs_and_focuses_output(
        cx: &mut TestAppContext,
    ) {
        let (panel, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        let dml = |affected: u64| TabularResult {
            columns: Vec::new(),
            rows: Vec::new(),
            rows_affected: Some(affected),
            truncated: false,
            editability: kestrel_core::Editability::Unknown,
            default_schema: None,
        };

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                assert!(!panel.apply_query_outcome_for_database(
                    Ok(dml(0)),
                    Some("CP".into()),
                    "BEGIN".into(),
                    Some(10),
                    true,
                    true,
                    window,
                    cx,
                ));
                assert!(!panel.apply_query_outcome_for_database(
                    Ok(dml(4)),
                    Some("CP".into()),
                    "INSERT INTO perms VALUES (1)".into(),
                    Some(25),
                    false,
                    true,
                    window,
                    cx,
                ));
                assert!(!panel.apply_query_outcome_for_database(
                    Ok(dml(0)),
                    Some("CP".into()),
                    "COMMIT".into(),
                    Some(12),
                    false,
                    true,
                    window,
                    cx,
                ));
            });
        });

        panel.read_with(vcx, |panel, _| {
            assert!(
                panel.result_tabs.is_empty(),
                "non-tabular statements must not spawn empty Result tabs"
            );
            assert_eq!(panel.result_tab, ResultTab::Output);
            assert_eq!(panel.output_log.len(), 3);
            assert_eq!(
                panel.output_log[1].status,
                OutputLogStatus::Success {
                    rows: 0,
                    rows_affected: Some(4),
                    has_columns: false,
                    duration_ms: 25,
                }
            );
        });
    }

    #[gpui_kit::test]
    fn explain_slow_query_button_emits_open_copilot(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_explain_behaviour(ExplainBehaviour::Plan(sample_plan(ExplainMode::Estimated)));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let events = Rc::new(RefCell::new(Vec::new()));
        let events_for_subscription = events.clone();
        let _subscription = vcx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &SqlPanelEvent, _| {
                events_for_subscription.borrow_mut().push(event.clone());
            })
        });

        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.debug_bounds("sql-explain-slow-query-ai").is_none(),
            "the slow-query button appears only with an execution plan"
        );

        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        set_editor_sql_and_selection(&editor, vcx, "SELECT * FROM orders", 2..2);
        trigger_explain(&panel, vcx, ExplainMode::Estimated);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.plan_view.is_some()
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("sql-explain-slow-query-ai").is_some());
        let expected_focus = panel.read_with(vcx, |panel, cx| panel.agent_focus(cx));
        assert!(matches!(expected_focus, AgentFocus::Sql { .. }));
        events.borrow_mut().clear();

        vcx.update(|window, cx| {
            window.click("sql-explain-slow-query-ai", cx);
        });
        let borrowed = events.borrow();
        let open = borrowed
            .iter()
            .find_map(|event| match event {
                SqlPanelEvent::OpenCopilot { focus, prompt } => Some((focus, prompt)),
                _ => None,
            })
            .expect("clicking the slow query AI button emits OpenCopilot");
        assert_eq!(open.0, &expected_focus);
        assert_eq!(
            open.1.as_deref(),
            Some(
                "Analyze this SQL query and its execution plan for bottlenecks and suggest concrete index or query optimizations."
            )
        );
    }

    fn set_result_filter_text(panel: &Entity<SqlPanel>, vcx: &mut VisualTestContext, text: &str) {
        let input = panel.read_with(vcx, |panel, _| {
            panel.result_tabs[0].view.filter_input.clone()
        });
        vcx.update(|window, cx| {
            input.update(cx, |input, cx| input.set_value(text, window, cx));
        });
        vcx.run_until_parked();
    }

    fn result_filter_text(panel: &Entity<SqlPanel>, vcx: &mut VisualTestContext) -> String {
        panel.read_with(vcx, |panel, cx| {
            panel.result_tabs[0]
                .view
                .filter_input
                .read(cx)
                .value()
                .to_string()
        })
    }

    #[gpui_kit::test]
    fn inline_filter_applies_composed_sql_and_rejects_invalid_expressions(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_query_result(TabularResult::new(
            vec![ColumnMeta::new("ID"), ColumnMeta::new("NOTE")],
            vec![
                vec![CellValue::Int(1), CellValue::text("first")],
                vec![CellValue::Int(2), CellValue::text("second")],
            ],
        ));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let base_sql = "SELECT * FROM \"dbo\".\"OBOP_ORDER\"";
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(base_sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.result_tabs.len() == 1
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));

        assert!(vcx.debug_bounds("result-where-input").is_some());
        assert!(button_disabled(vcx, "result-nav-back"));
        assert!(button_disabled(vcx, "result-nav-forward"));
        assert!(button_disabled(vcx, "result-where-clear"));
        let editor_before = editor.read_with(vcx, |editor, _| editor.value().to_string());

        // An unsafe/unbalanced filter is rejected without touching the current result or input.
        set_result_filter_text(&panel, vcx, "ID = 1 OR (");
        click_id(vcx, "result-where-apply");
        assert_eq!(executed.statements().len(), 1, "invalid filters run no SQL");
        let notice = panel
            .read_with(vcx, |panel, _| panel.notice.clone())
            .expect("filter rejection notice");
        assert!(notice.is_error);
        assert!(
            notice.text.starts_with("Filter rejected:"),
            "unexpected notice: {}",
            notice.text
        );
        assert_eq!(result_filter_text(&panel, vcx), "ID = 1 OR (");
        assert_eq!(
            table_cell_value(&panel, vcx, 1, 0),
            Some(CellValue::Int(2)),
            "the current grid must stay intact after a rejected filter"
        );
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(button_enabled(vcx, "result-where-clear"));

        // Pressing Enter in the filter input applies a valid predicate via compose_filter.
        set_result_filter_text(&panel, vcx, "ID = 1");
        let input = panel.read_with(vcx, |panel, _| {
            panel.result_tabs[0].view.filter_input.clone()
        });
        vcx.update(|window, cx| {
            input.update(cx, |input, cx| input.focus(window, cx));
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press("enter", cx));
        settle(vcx, |vcx| {
            executed.statements().len() == 2
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        let statements = executed.statements();
        let expected_sql = "SELECT * FROM \"dbo\".\"OBOP_ORDER\" WHERE (\nID = 1\n)";
        assert_eq!(statements[1].sql, expected_sql);
        assert!(
            !statements[1].read_only,
            "writable sessions must not force read_only on navigation"
        );
        assert!(statements[1].resolve_edit_target);
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tabs.len()),
            1,
            "applying a filter must reuse the same result tab"
        );
        assert_eq!(
            editor.read_with(vcx, |editor, _| editor.value().to_string()),
            editor_before,
            "the SQL editor text must never be modified by filtering"
        );
        panel.read_with(vcx, |panel, _| {
            let view = &panel.result_tabs[0].view;
            assert_eq!(view.base_sql, base_sql);
            assert_eq!(view.filter, "ID = 1");
            assert_eq!(view.sql, expected_sql);
            assert!(view.source.is_some());
        });
        assert_eq!(result_filter_text(&panel, vcx), "ID = 1");

        // Applying unchanged filter text is a no-op.
        vcx.update(|window, cx| {
            input.update(cx, |input, cx| input.focus(window, cx));
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press("enter", cx));
        vcx.run_until_parked();
        assert_eq!(executed.statements().len(), 2);
    }

    #[gpui_kit::test]
    fn result_history_restores_pending_edits_with_zero_queries_and_clears_forward(
        cx: &mut TestAppContext,
    ) {
        let executed = Arc::new(Executed::default());
        executed.set_query_result(editable_result());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let base_sql = "SELECT * FROM \"public\".\"users\"";
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(base_sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.running.is_none() && panel.result_tabs.len() == 1
            })
        });

        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("name column is nullable");
        });
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.pending_edit_count(cx)),
            1
        );
        let statements_after_base = executed.statements().len();

        set_result_filter_text(&panel, vcx, "id = 1");
        click_id(vcx, "result-where-apply");
        settle(vcx, |vcx| {
            executed.statements().len() == statements_after_base + 1
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        panel.read_with(vcx, |panel, cx| {
            let tab = &panel.result_tabs[0];
            assert_eq!(tab.view.filter, "id = 1");
            assert_eq!(tab.back.len(), 1);
            assert_eq!(tab.back[0].table.pending_edit_count(cx), 1);
            assert!(tab.forward.is_empty());
        });
        let generation_filtered = panel.read_with(vcx, |panel, _| panel.result_generation);
        let statements_before_history = executed.statements().len();

        // Back restores the old view and its pending edit with zero DB queries.
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.go_back(window, cx));
        });
        vcx.run_until_parked();
        assert_eq!(executed.statements().len(), statements_before_history);
        panel.read_with(vcx, |panel, cx| {
            let tab = &panel.result_tabs[0];
            assert_eq!(tab.view.filter, "");
            assert!(tab.back.is_empty());
            assert_eq!(tab.forward.len(), 1);
            assert_eq!(tab.forward[0].filter, "id = 1");
            assert_eq!(panel.table.pending_edit_count(cx), 1);
            assert!(panel.result_generation > generation_filtered);
        });
        assert_eq!(
            table_cell_value(&panel, vcx, 0, 1),
            Some(CellValue::Null),
            "the pending edit must be back in the active grid"
        );
        assert_eq!(result_filter_text(&panel, vcx), "");

        // Forward steps back to the filtered view with zero DB queries.
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.go_forward(window, cx));
        });
        vcx.run_until_parked();
        assert_eq!(executed.statements().len(), statements_before_history);
        panel.read_with(vcx, |panel, _| {
            let tab = &panel.result_tabs[0];
            assert_eq!(tab.view.filter, "id = 1");
            assert_eq!(tab.back.len(), 1);
            assert!(tab.forward.is_empty());
        });

        // Navigate back again, then apply a new filter: the cleared forward history is gone.
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.go_back(window, cx));
        });
        vcx.run_until_parked();
        set_result_filter_text(&panel, vcx, "id = 2");
        click_id(vcx, "result-where-apply");
        settle(vcx, |vcx| {
            executed.statements().len() == statements_before_history + 1
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        panel.read_with(vcx, |panel, cx| {
            let tab = &panel.result_tabs[0];
            assert_eq!(tab.view.filter, "id = 2");
            assert!(tab.forward.is_empty(), "new navigation clears forward");
            assert_eq!(tab.back.len(), 1);
            assert_eq!(tab.back[0].table.pending_edit_count(cx), 1);
        });
    }

    #[cfg(target_os = "macos")]
    #[gpui_kit::test]
    fn edit_menu_copies_the_cell_only_while_the_grid_is_focused(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_query_result(TabularResult::new(
            vec![ColumnMeta::new("ID"), ColumnMeta::new("NOTE")],
            vec![vec![CellValue::Int(1), CellValue::text("row")]],
        ));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql("SELECT * FROM \"dbo\".\"ORDERS\"".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            executed.statements().len() == 1
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        let (grid, filter) = panel.update(vcx, |panel, cx| {
            panel
                .table
                .state()
                .update(cx, |table, cx| table.set_selected_cell(0, 2, cx));
            (
                panel.table.focus_handle(cx),
                panel.result_tabs[0].view.filter_input.clone(),
            )
        });
        let copy = |vcx: &mut VisualTestContext| {
            vcx.update(|window, cx| {
                window.render_frame(cx);
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("before".to_string()));
                window.dispatch_action(Box::new(gpui_kit::component::input::Copy), cx);
            });
            vcx.run_until_parked();
            vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
        };

        vcx.update(|window, cx| {
            window.activate_window();
            filter.update(cx, |input, cx| input.focus(window, cx));
        });
        assert_eq!(copy(vcx).as_deref(), Some("before"));

        vcx.update(|window, cx| window.focus(&grid, cx));
        assert_eq!(copy(vcx).as_deref(), Some("row"));
    }

    #[gpui_kit::test]
    fn alt_left_twice_walks_back_and_moves_focus_to_the_restored_table(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_query_result(TabularResult::new(
            vec![ColumnMeta::new("ID"), ColumnMeta::new("NOTE")],
            vec![vec![CellValue::Int(1), CellValue::text("row")]],
        ));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(
                    "SELECT * FROM \"dbo\".\"OBOP_ORDER\"".to_string(),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            executed.statements().len() == 1
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        for (expected_len, filter) in [(2, "ID = 1"), (3, "ID = 2")] {
            set_result_filter_text(&panel, vcx, filter);
            click_id(vcx, "result-where-apply");
            settle(vcx, |vcx| {
                executed.statements().len() == expected_len
                    && panel.read_with(vcx, |panel, _| panel.running.is_none())
            });
        }
        panel.read_with(vcx, |panel, _| {
            let tab = &panel.result_tabs[0];
            assert_eq!(tab.view.filter, "ID = 2");
            assert_eq!(tab.back.len(), 2);
        });
        let statements_before = executed.statements().len();

        let handle = panel.read_with(vcx, |panel, cx| panel.table.focus_handle(cx));
        vcx.update(|window, cx| {
            window.activate_window();
            window.focus(&handle, cx);
            window.render_frame(cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press("alt-left", cx));
        vcx.run_until_parked();
        assert_eq!(executed.statements().len(), statements_before);
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.result_tabs[0].view.filter, "ID = 1");
            assert_eq!(panel.result_tabs[0].back.len(), 1);
            assert_eq!(panel.result_tabs[0].forward.len(), 1);
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.update(|window, cx| {
                panel.read_with(cx, |panel, cx| {
                    panel.table.focus_handle(cx).is_focused(window)
                })
            }),
            "Back must move focus to the restored table so another Alt+Left still works"
        );

        // No re-focusing in between: the second Alt+Left must still reach SqlResultGrid.
        vcx.update(|window, cx| window.press("alt-left", cx));
        vcx.run_until_parked();
        assert_eq!(executed.statements().len(), statements_before);
        panel.read_with(vcx, |panel, _| {
            let tab = &panel.result_tabs[0];
            assert_eq!(tab.view.filter, "");
            assert!(tab.back.is_empty());
            assert_eq!(tab.forward.len(), 2);
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.update(|window, cx| {
            panel.read_with(cx, |panel, cx| {
                panel.table.focus_handle(cx).is_focused(window)
            })
        }));
    }

    #[gpui_kit::test]
    fn filter_navigation_uses_the_tab_database_after_active_database_switch(
        cx: &mut TestAppContext,
    ) {
        let executed = Arc::new(Executed::default());
        executed.set_query_result(TabularResult::new(
            vec![ColumnMeta::new("ID"), ColumnMeta::new("NOTE")],
            vec![vec![CellValue::Int(4), CellValue::text("row")]],
        ));
        let (panel, vcx) = ready_panel(cx, executed.clone());
        panel.update(vcx, |panel, cx| {
            panel.set_active_database(Some("score_rp".to_string()), cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.active_database() == Some("score_rp")
                    && panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        let base_sql = "SELECT * FROM \"dbo\".\"OBOP_ORDER\"";
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(base_sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            executed.statements().len() == 1
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        assert_eq!(
            executed.statements()[0].database.as_deref(),
            Some("score_rp")
        );

        panel.update(vcx, |panel, cx| {
            panel.set_active_database(None, cx);
        });
        vcx.run_until_parked();
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.active_database().map(str::to_string)),
            None
        );

        set_result_filter_text(&panel, vcx, "ID = 4");
        click_id(vcx, "result-where-apply");
        settle(vcx, |vcx| {
            executed.statements().len() == 2
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        let statements = executed.statements();
        assert_eq!(
            statements[1].database.as_deref(),
            Some("score_rp"),
            "navigation must execute against the result view's original database"
        );
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.result_database.as_deref(), Some("score_rp"));
            assert_eq!(
                panel.result_tabs[0].view.database.as_deref(),
                Some("score_rp")
            );
        });
    }

    #[test]
    fn fk_lookup_follows_the_database_the_console_uses() {
        let name = |sql: &str, schema: Option<&str>, dialect: Dialect| {
            let source = parse_single_table_query(sql, dialect).expect("single table");
            fk_source_name(&source, schema, dialect)
        };
        let orders = "SELECT * FROM orders";
        assert_eq!(
            name(orders, Some("b"), Dialect::MySql).as_deref(),
            Some("`b`.`orders`")
        );
        assert_eq!(
            name(orders, Some(" b"), Dialect::MySql).as_deref(),
            Some("` b`.`orders`"),
            "a database name may start with a space"
        );
        assert_eq!(name(orders, None, Dialect::MySql), None);
        assert_eq!(
            name("SELECT * FROM a.orders", Some("b"), Dialect::MySql).as_deref(),
            Some("`a`.`orders`")
        );
        assert_eq!(name("SELECT * FROM a.orders", None, Dialect::MySql), None);
        assert_eq!(
            name(orders, None, Dialect::Postgres).as_deref(),
            Some("\"orders\"")
        );
    }

    fn fk_order_result() -> TabularResult {
        TabularResult::new(
            vec![
                ColumnMeta {
                    name: "ID".to_string(),
                    type_name: Some("int".to_string()),
                    nullable: Some(false),
                },
                ColumnMeta {
                    name: "ORG_ID".to_string(),
                    type_name: Some("int".to_string()),
                    nullable: Some(true),
                },
                ColumnMeta {
                    name: "NOTE".to_string(),
                    type_name: Some("nvarchar(50)".to_string()),
                    nullable: Some(true),
                },
            ],
            vec![
                vec![
                    CellValue::Int(1),
                    CellValue::Int(7),
                    CellValue::text("first"),
                ],
                vec![
                    CellValue::Int(2),
                    CellValue::Null,
                    CellValue::text("second"),
                ],
            ],
        )
    }

    #[gpui_kit::test]
    fn fk_badges_work_on_read_only_connections_and_go_to_navigates_to_the_reference(
        cx: &mut TestAppContext,
    ) {
        let executed = Arc::new(Executed::default());
        executed.set_query_result(fk_order_result());
        let mut profile = layout_profile();
        profile.read_only = true;
        let (panel, vcx) = ready_panel_with_profile(cx, profile, executed.clone());
        let editor = panel.read_with(vcx, |panel, _| panel.editor.clone());
        let base_sql = "SELECT * FROM \"dbo\".\"OBOP_ORDER\"";
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(base_sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.running.is_none()
                    && panel.result_tabs.len() == 1
                    && panel.table.fk_links(cx).len() == 1
            })
        });
        let editor_before = editor.read_with(vcx, |editor, _| editor.value().to_string());
        assert!(
            executed
                .described()
                .iter()
                .any(|request| request.name == "\"dbo\".\"OBOP_ORDER\""),
            "read-only connections must resolve FK metadata from the parsed source"
        );
        panel.read_with(vcx, |panel, cx| {
            let links = panel.table.fk_links(cx);
            let link = &links[0];
            assert_eq!(link.name, "FK_OBOP_ORDER_ORG");
            assert_eq!(link.ref_table.schema.as_deref(), Some("dbo"));
            assert_eq!(link.ref_table.name, "ORG");
            assert_eq!(link.pairs.len(), 1);
            assert_eq!(link.pairs[0].data_col, Some(1));
            assert_eq!(link.pairs[0].ref_col, "ID");
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("result-fk-badge-1").is_some());
        assert!(vcx.debug_bounds("result-fk-badge-0").is_none());

        executed.set_query_result(TabularResult::new(
            vec![ColumnMeta::new("ID"), ColumnMeta::new("NAME")],
            vec![vec![CellValue::Int(7), CellValue::text("Org Seven")]],
        ));
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                let tab_id = panel.active_result_tab_id.expect("active tab");
                panel.handle_fk_action(tab_id, FkAction::GoTo, 0, 0, window, cx);
            });
        });
        settle(vcx, |vcx| {
            executed.statements().len() == 2
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        let statements = executed.statements();
        assert!(
            statements[1].sql.contains("\"dbo\".\"ORG\"")
                && statements[1].sql.contains("\"ID\" = 7")
                && statements[1].sql.contains("LIMIT 100"),
            "unexpected GoTo SQL: {}",
            statements[1].sql
        );
        assert!(statements[1].read_only);
        assert_eq!(statements[1].max_rows, Some(500));
        panel.read_with(vcx, |panel, _| {
            let tab = &panel.result_tabs[0];
            assert_eq!(tab.title, "dbo.ORG");
            assert_eq!(tab.view.title, "dbo.ORG");
            assert_eq!(tab.view.base_sql, "SELECT * FROM \"dbo\".\"ORG\" LIMIT 100");
            assert_eq!(tab.view.filter, "\"ID\" = 7");
            assert_eq!(tab.back.len(), 1);
        });
        assert_eq!(result_filter_text(&panel, vcx), "\"ID\" = 7");
        assert_eq!(
            editor.read_with(vcx, |editor, _| editor.value().to_string()),
            editor_before,
            "Go to must not change the SQL editor text"
        );
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("result-where-input").is_some());
        assert!(button_enabled(vcx, "result-where-clear"));
        assert!(button_enabled(vcx, "result-nav-back"));

        // Back returns straight to the previous table with zero queries.
        let statements_before_back = executed.statements().len();
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.go_back(window, cx));
        });
        vcx.run_until_parked();
        assert_eq!(executed.statements().len(), statements_before_back);
        panel.read_with(vcx, |panel, _| {
            let tab = &panel.result_tabs[0];
            assert_eq!(tab.title, "dbo.OBOP_ORDER");
            assert_eq!(tab.view.title, "dbo.OBOP_ORDER");
            assert_eq!(tab.view.base_sql, base_sql);
            assert_eq!(tab.view.filter, "");
            assert!(tab.forward.len() == 1);
        });
        assert_eq!(table_cell_value(&panel, vcx, 0, 1), Some(CellValue::Int(7)));

        // Forward restores the referenced-table view, then clearing the filter shows the
        // full referenced table.
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.go_forward(window, cx));
        });
        vcx.run_until_parked();
        assert_eq!(result_filter_text(&panel, vcx), "\"ID\" = 7");
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.result_tabs[0].title, "dbo.ORG");
        });
        click_id(vcx, "result-where-clear");
        settle(vcx, |vcx| {
            executed.statements().len() == statements_before_back + 1
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        let statements = executed.statements();
        assert_eq!(
            statements.last().map(|statement| statement.sql.as_str()),
            Some("SELECT * FROM \"dbo\".\"ORG\" LIMIT 100")
        );
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.result_tabs[0].view.filter, "");
            assert_eq!(
                panel.result_tabs[0].view.base_sql,
                "SELECT * FROM \"dbo\".\"ORG\" LIMIT 100"
            );
        });
        assert_eq!(result_filter_text(&panel, vcx), "");
    }

    #[gpui_kit::test]
    fn fk_cell_context_menu_selects_the_cell_and_offers_go_to(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_query_result(fk_order_result());
        let mut profile = layout_profile();
        profile.read_only = true;
        let (panel, vcx) = ready_panel_with_profile(cx, profile, executed.clone());
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(
                    "SELECT * FROM \"dbo\".\"OBOP_ORDER\"".to_string(),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.running.is_none() && panel.table.fk_links(cx).len() == 1
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));

        executed.set_query_result(TabularResult::new(
            vec![ColumnMeta::new("ID"), ColumnMeta::new("NAME")],
            vec![vec![CellValue::Int(7), CellValue::text("Org Seven")]],
        ));
        vcx.update(|window, cx| {
            window.activate_window();
            window.right_click(table_cell_id(0, 2), cx);
        });
        vcx.run_until_parked();

        let mut menu_ready = false;
        for _ in 0..20 {
            vcx.update(|window, cx| window.render_frame(cx));
            vcx.run_until_parked();
            if vcx.update(|window, _| {
                window.try_find_by_label("Go to dbo.ORG").is_some()
                    && window
                        .try_find_by_label(&format!(
                            "Quick preview ({})",
                            shortcuts::label(shortcuts::PREVIEW_ROW)
                        ))
                        .is_some()
            }) {
                menu_ready = true;
                break;
            }
        }
        assert!(
            menu_ready,
            "right-click on a FK cell must open its context menu"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.table.selected_data_cell(cx)),
            Some((0, 1)),
            "opening the context menu must select the clicked cell"
        );

        vcx.update(|window, cx| window.press("down", cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.press("enter", cx));
        settle(vcx, |vcx| {
            executed.statements().len() == 2
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.result_tabs[0].view.filter, "\"ID\" = 7");
        });
    }

    #[gpui_kit::test]
    fn fk_badges_map_base_column_names_when_the_projection_uses_aliases(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let mut result = TabularResult::new(
            vec![
                ColumnMeta {
                    name: "order_id".to_string(),
                    type_name: Some("int".to_string()),
                    nullable: Some(false),
                },
                ColumnMeta {
                    name: "org".to_string(),
                    type_name: Some("int".to_string()),
                    nullable: Some(true),
                },
            ],
            vec![vec![CellValue::Int(1), CellValue::Int(7)]],
        );
        result.editability = Editability::Editable(Arc::new(EditTarget {
            dialect: Dialect::Postgres,
            database: None,
            schema: "dbo".to_string(),
            table: "OBOP_ORDER".to_string(),
            columns: vec![
                Some(EditColumn {
                    name: "ID".to_string(),
                    sql_type: "int".to_string(),
                    class: ValueClass::Integer,
                    nullable: false,
                    editable: Err("primary key columns cannot be edited".to_string()),
                    comparable: true,
                }),
                Some(EditColumn {
                    name: "ORG_ID".to_string(),
                    sql_type: "int".to_string(),
                    class: ValueClass::Integer,
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
            ],
            key: vec![0],
        }));
        executed.set_query_result(result);
        let (panel, vcx) = ready_panel(cx, executed.clone());
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(
                    "SELECT ID AS order_id, ORG_ID AS org FROM dbo.OBOP_ORDER".to_string(),
                    window,
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.running.is_none() && panel.table.fk_links(cx).len() == 1
            })
        });
        assert!(
            executed
                .described()
                .iter()
                .any(|request| request.name == "\"dbo\".\"OBOP_ORDER\""),
            "the edit target's base table must be described"
        );
        panel.read_with(vcx, |panel, cx| {
            let links = panel.table.fk_links(cx);
            assert_eq!(links.len(), 1);
            assert_eq!(links[0].pairs[0].data_col, Some(1));
            assert_eq!(links[0].pairs[0].ref_col, "ID");
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("result-fk-badge-1").is_some());
        assert!(vcx.debug_bounds("result-fk-badge-0").is_none());
    }

    #[gpui_kit::test]
    fn ctrl_q_opens_row_preview_for_fk_cell_and_go_to_row_navigates(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_query_result(fk_order_result());
        let mut profile = layout_profile();
        profile.read_only = true;
        let (panel, vcx) = ready_panel_with_profile(cx, profile, executed.clone());
        let base_sql = "SELECT * FROM \"dbo\".\"OBOP_ORDER\"";
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(base_sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.running.is_none()
                    && panel.result_tabs.len() == 1
                    && panel.table.fk_links(cx).len() == 1
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));

        // A FK cell whose key value is NULL must show a notice instead of opening a dialog.
        select_grid_cell(&panel, vcx, 1, 2);
        let handle = panel.read_with(vcx, |panel, cx| panel.table.focus_handle(cx));
        vcx.update(|window, cx| {
            window.activate_window();
            window.focus(&handle, cx);
            window.press("ctrl-q", cx);
        });
        vcx.run_until_parked();
        assert!(
            !vcx.update(|window, cx| window.has_active_dialog(cx)),
            "a NULL foreign key value must not open the preview dialog"
        );
        let notice = panel
            .read_with(vcx, |panel, _| panel.notice.clone())
            .expect("NULL key notice");
        assert!(notice.is_error);
        assert!(notice.text.contains("NULL"), "{}", notice.text);
        assert_eq!(executed.statements().len(), 1);

        // Ctrl+Q on a valid FK cell fetches one referenced row and shows RowPreviewView.
        let org_result = TabularResult::new(
            vec![
                ColumnMeta {
                    name: "ID".to_string(),
                    type_name: Some("int".to_string()),
                    nullable: Some(false),
                },
                ColumnMeta {
                    name: "NAME".to_string(),
                    type_name: Some("text".to_string()),
                    nullable: Some(true),
                },
            ],
            vec![vec![CellValue::Int(7), CellValue::text("Org Seven")]],
        );
        executed.set_query_result(org_result);
        select_grid_cell(&panel, vcx, 0, 2);
        vcx.update(|window, cx| {
            window.activate_window();
            window.focus(&handle, cx);
            window.press("ctrl-q", cx);
        });
        settle(vcx, |vcx| {
            executed.statements().len() == 2
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        let statements = executed.statements();
        let preview = &statements[1];
        assert_eq!(preview.max_rows, Some(1));
        assert!(!preview.resolve_edit_target);
        assert!(preview.read_only);
        assert!(
            preview.sql.contains("\"dbo\".\"ORG\"") && preview.sql.contains("\"ID\" = 7"),
            "unexpected preview SQL: {}",
            preview.sql
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tabs.len()),
            1,
            "quick preview must not add a result tab"
        );
        panel.read_with(vcx, |panel, _| {
            let tab = &panel.result_tabs[0];
            assert!(tab.back.is_empty());
            assert!(tab.forward.is_empty());
            assert_eq!(tab.view.filter, "");
        });

        let mut label_seen = false;
        for _ in 0..200 {
            vcx.update(|window, cx| window.render_frame(cx));
            vcx.run_until_parked();
            if vcx.update(|window, _| {
                window.try_find_by_label("ID: 7").is_some()
                    && window.try_find_by_label("NAME: Org Seven").is_some()
            }) {
                label_seen = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            vcx.update(|window, cx| window.has_active_dialog(cx)),
            "Ctrl+Q must open the RowPreview dialog"
        );
        assert!(vcx.debug_bounds("row-preview-dialog").is_some());
        assert!(vcx.debug_bounds("row-preview-field-0").is_some());
        assert!(vcx.debug_bounds("row-preview-field-1").is_some());
        assert!(
            label_seen,
            "the preview must show the referenced row fields"
        );

        click_id(vcx, "row-preview-go-to");
        settle(vcx, |vcx| {
            executed.statements().len() == 3
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        panel.read_with(vcx, |panel, _| {
            let tab = &panel.result_tabs[0];
            assert_eq!(tab.view.base_sql, "SELECT * FROM \"dbo\".\"ORG\" LIMIT 100");
            assert_eq!(tab.view.filter, "\"ID\" = 7");
            assert_eq!(tab.back.len(), 1);
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    }

    #[gpui_kit::test]
    fn closing_row_preview_dialog_cancels_its_in_flight_query(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_query_result(fk_order_result());
        let mut profile = layout_profile();
        profile.read_only = true;
        let (panel, vcx) = ready_panel_with_profile(cx, profile, executed.clone());
        let base_sql = "SELECT * FROM \"dbo\".\"OBOP_ORDER\"";
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(base_sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.running.is_none()
                    && panel.result_tabs.len() == 1
                    && panel.table.fk_links(cx).len() == 1
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));

        // The preview query hangs until its cancellation token fires.
        executed.set_wait_for_cancel(true);
        vcx.update(|_, cx| cx.set_reduce_motion(true));
        select_grid_cell(&panel, vcx, 0, 2);
        let handle = panel.read_with(vcx, |panel, cx| panel.table.focus_handle(cx));
        vcx.update(|window, cx| {
            window.activate_window();
            window.focus(&handle, cx);
            window.press("ctrl-q", cx);
        });
        settle(vcx, |_| executed.statements().len() == 2);
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.update(|window, cx| window.has_active_dialog(cx)),
            "Ctrl+Q must open the RowPreview dialog while the query is pending"
        );

        click_id(vcx, "row-preview-close");
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.run_until_parked();

        let preview = executed.statements()[1].clone();
        let token = preview
            .cancel
            .expect("preview request carries a cancellation token");
        assert!(
            token.is_cancelled(),
            "closing the RowPreview dialog must cancel the in-flight preview query"
        );
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    }

    type PanelPairCapture = Rc<RefCell<(Option<Entity<SqlPanel>>, Option<Entity<SqlPanel>>)>>;

    struct SqlPanelsHost {
        panels: Vec<Entity<SqlPanel>>,
    }

    impl Render for SqlPanelsHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().children(self.panels.iter().cloned())
        }
    }

    fn build_two_ready_panels(
        cx: &mut TestAppContext,
        executed: Arc<Executed>,
    ) -> (Entity<SqlPanel>, Entity<SqlPanel>, &mut VisualTestContext) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            install_services(cx, executed);
        });
        let captured: PanelPairCapture = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profile = layout_profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let first = cx.new(|cx| {
                SqlPanel::new(
                    profile.clone(),
                    profiles.clone(),
                    connections.clone(),
                    window,
                    cx,
                )
            });
            let second = cx.new(|cx| SqlPanel::new(profile, profiles, connections, window, cx));
            *capture.borrow_mut() = (Some(first.clone()), Some(second.clone()));
            let host = cx.new(|_| SqlPanelsHost {
                panels: vec![first, second],
            });
            gpui_kit::component::Root::new(host, window, cx)
        });
        let (first, second) = {
            let mut guard = captured.borrow_mut();
            (guard.0.take(), guard.1.take())
        };
        let first = first.expect("first SQL panel");
        let second = second.expect("second SQL panel");
        settle(vcx, |vcx| {
            first.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            }) && second.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        (first, second, vcx)
    }

    fn run_sql_statement(
        panel: &Entity<SqlPanel>,
        vcx: &mut VisualTestContext,
        executed: &Executed,
        sql: &str,
    ) -> ExecutedStatement {
        let before = executed.statements().len();
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            executed.statements().len() > before
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        executed
            .statements()
            .last()
            .expect("a statement was recorded")
            .clone()
    }

    #[gpui_kit::test]
    fn tabs_on_the_same_connection_reuse_their_own_execution_sessions(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (first, second, vcx) = build_two_ready_panels(cx, executed.clone());

        let first_query = run_sql_statement(&first, vcx, &executed, "SELECT 1");
        assert_ne!(first_query.session_id, BASE_SESSION_ID);
        let first_again = run_sql_statement(&first, vcx, &executed, "SELECT 2");
        assert_eq!(
            first_query.session_id, first_again.session_id,
            "one tab must reuse its own session across queries"
        );

        let second_query = run_sql_statement(&second, vcx, &executed, "SELECT 3");
        assert_ne!(second_query.session_id, BASE_SESSION_ID);
        assert_ne!(
            second_query.session_id, first_query.session_id,
            "two tabs on the same profile and database must use different sessions"
        );
        let first_after_second = run_sql_statement(&first, vcx, &executed, "SELECT 4");
        assert_eq!(first_after_second.session_id, first_query.session_id);
    }

    #[gpui_kit::test]
    fn closing_one_tab_drops_only_its_session(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (first, second, vcx) = build_two_ready_panels(cx, executed.clone());
        let first_session = run_sql_statement(&first, vcx, &executed, "SELECT 1").session_id;
        let second_session = run_sql_statement(&second, vcx, &executed, "SELECT 2").session_id;
        assert_ne!(first_session, second_session);

        vcx.update(|window, cx| {
            first.update(cx, |panel, cx| panel.on_removed(window, cx));
        });
        settle(vcx, |_| {
            executed.dropped_sessions().contains(&first_session)
        });
        assert!(
            !executed.dropped_sessions().contains(&second_session),
            "closing one tab must leave the other tab's session alive"
        );
        let after_close = run_sql_statement(&second, vcx, &executed, "SELECT 3");
        assert_eq!(after_close.session_id, second_session);
    }

    #[gpui_kit::test]
    fn reconnecting_opens_a_fresh_tab_session(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());

        let before = run_sql_statement(&panel, vcx, &executed, "SELECT 1").session_id;
        assert_ne!(before, BASE_SESSION_ID);

        connections.update(vcx, |manager, cx| manager.disconnect(id, cx));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.status(id) == ConnectionStatus::Idle
            })
        });
        connections.update(vcx, |manager, cx| manager.ensure_connected(id, cx));
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        let after = run_sql_statement(&panel, vcx, &executed, "SELECT 2").session_id;
        assert_ne!(
            after, before,
            "reconnecting must open a fresh execution session"
        );
        assert_ne!(after, BASE_SESSION_ID);
        settle(vcx, |_| executed.dropped_sessions().contains(&before));
        assert!(
            executed.dropped_sessions().contains(&before),
            "the old execution session must be dropped after reconnect"
        );
    }

    #[gpui_kit::test]
    fn reconnecting_drops_stale_sessions_from_both_tabs(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (first, second, vcx) = build_two_ready_panels(cx, executed.clone());
        let id = first.read_with(vcx, |panel, _| panel.profile.id);
        let connections = first.read_with(vcx, |panel, _| panel.connections.clone());

        let first_before = run_sql_statement(&first, vcx, &executed, "SELECT 1").session_id;
        let second_before = run_sql_statement(&second, vcx, &executed, "SELECT 2").session_id;
        assert_ne!(first_before, BASE_SESSION_ID);
        assert_ne!(second_before, BASE_SESSION_ID);
        assert_ne!(first_before, second_before);

        connections.update(vcx, |manager, cx| manager.disconnect(id, cx));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.status(id) == ConnectionStatus::Idle
            })
        });
        connections.update(vcx, |manager, cx| manager.ensure_connected(id, cx));
        settle(vcx, |vcx| {
            first.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            }) && second.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        let first_after = run_sql_statement(&first, vcx, &executed, "SELECT 3").session_id;
        let second_after = run_sql_statement(&second, vcx, &executed, "SELECT 4").session_id;
        assert_ne!(first_after, first_before);
        assert_ne!(second_after, second_before);
        settle(vcx, |_| {
            let dropped = executed.dropped_sessions();
            dropped.contains(&first_before) && dropped.contains(&second_before)
        });
        let dropped = executed.dropped_sessions();
        assert!(
            dropped.contains(&first_before) && dropped.contains(&second_before),
            "reconnecting must prune and drop the old session of every tab"
        );
    }

    #[gpui_kit::test]
    fn reconnecting_prunes_stale_none_fallback_sessions(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_sessions_enabled(false);
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());

        let before = run_sql_statement(&panel, vcx, &executed, "SELECT 1").session_id;
        assert_eq!(before, BASE_SESSION_ID);
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.console_sessions.len()),
            1
        );

        connections.update(vcx, |manager, cx| manager.disconnect(id, cx));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.status(id) == ConnectionStatus::Idle
            })
        });
        connections.update(vcx, |manager, cx| manager.ensure_connected(id, cx));
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });

        let after = run_sql_statement(&panel, vcx, &executed, "SELECT 2").session_id;
        assert_eq!(after, BASE_SESSION_ID);
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.console_sessions.len()),
            1,
            "the stale fallback session must be pruned when its base provider is replaced"
        );
    }

    #[gpui_kit::test]
    fn switching_database_away_and_back_reuses_each_databases_tab_session(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = ready_panel(cx, executed.clone());

        let primary_before = run_sql_statement(&panel, vcx, &executed, "SELECT 1").session_id;
        assert_ne!(primary_before, BASE_SESSION_ID);

        panel.update(vcx, |panel, cx| {
            panel.set_active_database(Some("score_rp".to_string()), cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.active_database() == Some("score_rp")
                    && panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        let score_before = run_sql_statement(&panel, vcx, &executed, "SELECT 2").session_id;
        assert_ne!(score_before, BASE_SESSION_ID);
        assert_ne!(score_before, primary_before);

        panel.update(vcx, |panel, cx| panel.set_active_database(None, cx));
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.active_database().is_none()
                    && panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        let primary_again = run_sql_statement(&panel, vcx, &executed, "SELECT 3").session_id;
        assert_eq!(
            primary_again, primary_before,
            "the primary database's session must be reused"
        );

        panel.update(vcx, |panel, cx| {
            panel.set_active_database(Some("score_rp".to_string()), cx);
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.active_database() == Some("score_rp")
                    && panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        let score_again = run_sql_statement(&panel, vcx, &executed, "SELECT 4").session_id;
        assert_eq!(
            score_again, score_before,
            "the secondary database's session must be reused"
        );
    }

    #[gpui_kit::test]
    fn fk_preview_uses_base_provider_while_fk_navigation_uses_tab_session(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_query_result(fk_order_result());
        let (panel, vcx) = ready_panel(cx, executed.clone());
        let base_sql = "SELECT * FROM \"dbo\".\"OBOP_ORDER\"";
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql(base_sql.to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.running.is_none()
                    && panel.result_tabs.len() == 1
                    && panel.table.fk_links(cx).len() == 1
                    && executed.statements().len() == 1
            })
        });
        let tab_session = executed.statements()[0].session_id;
        assert_ne!(tab_session, BASE_SESSION_ID);

        executed.set_query_result(TabularResult::new(
            vec![ColumnMeta::new("ID"), ColumnMeta::new("NAME")],
            vec![vec![CellValue::Int(7), CellValue::text("Org Seven")]],
        ));
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                let tab_id = panel.active_result_tab_id.expect("active tab");
                panel.handle_fk_action(tab_id, FkAction::Preview, 0, 0, window, cx);
            });
        });
        settle(vcx, |_| executed.statements().len() == 2);
        let preview = executed.statements()[1].clone();
        assert_eq!(
            preview.session_id, BASE_SESSION_ID,
            "FK row preview must run on the shared base provider"
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                let tab_id = panel.active_result_tab_id.expect("active tab");
                panel.handle_fk_action(tab_id, FkAction::GoTo, 0, 0, window, cx);
            });
        });
        settle(vcx, |vcx| {
            executed.statements().len() == 3
                && panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
        assert_eq!(
            executed.statements()[2].session_id,
            tab_session,
            "FK navigation must run on the tab's session"
        );
    }

    const MYSQL_TABLE_CHECK: &str = "SHOW CREATE TABLE `dbo`.`ORG`";

    /// Opens a MySQL console that shows a result with a foreign key to `dbo.ORG`.
    fn mysql_fk_panel(
        cx: &mut TestAppContext,
        executed: Arc<Executed>,
        read_only: bool,
    ) -> (Entity<SqlPanel>, &mut VisualTestContext) {
        let mut result = fk_order_result();
        result.default_schema = Some("dbo".to_string());
        executed.set_query_result(result);
        let mut profile = layout_profile_for(ServiceKind::MySql);
        profile.read_only = read_only;
        let (panel, vcx) = ready_panel_with_profile(cx, profile, executed.clone());
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.run_sql("SELECT * FROM `dbo`.`OBOP_ORDER`".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.running.is_none() && panel.table.fk_links(cx).len() == 1
            })
        });
        executed.set_query_result(editable_result());
        (panel, vcx)
    }

    fn go_to_reference(panel: &Entity<SqlPanel>, vcx: &mut VisualTestContext) {
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                let tab_id = panel.active_result_tab_id.expect("active tab");
                panel.handle_fk_action(tab_id, FkAction::GoTo, 0, 0, window, cx);
            });
        });
        vcx.run_until_parked();
    }

    fn wait_until_idle(panel: &Entity<SqlPanel>, vcx: &mut VisualTestContext) {
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.running.is_none())
        });
    }

    fn table_definition(definition: CellValue) -> TabularResult {
        TabularResult::new(
            vec![ColumnMeta::new("Table"), ColumnMeta::new("Create Table")],
            vec![vec![CellValue::text("ORG"), definition]],
        )
    }

    #[gpui_kit::test]
    fn mysql_fk_navigation_checks_the_table_in_the_tab_session(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let definition = CellValue::text("CREATE TABLE `ORG` (`ID` int)");
        executed.set_query_result_for_sql(MYSQL_TABLE_CHECK, table_definition(definition));
        let (panel, vcx) = mysql_fk_panel(cx, executed.clone(), false);

        go_to_reference(&panel, vcx);
        wait_until_idle(&panel, vcx);

        let statements = executed.statements();
        assert_eq!(statements.len(), 3);
        assert_eq!(statements[1].sql, MYSQL_TABLE_CHECK);
        assert_eq!(statements[1].max_rows, Some(1));
        assert!(!statements[1].resolve_edit_target);
        assert!(statements[2].sql.contains("FROM `dbo`.`ORG`"));
        assert_eq!(statements[1].session_id, statements[0].session_id);
        assert_eq!(statements[2].session_id, statements[0].session_id);
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.result_tabs[0].title, "dbo.ORG");
        });
    }

    #[gpui_kit::test]
    fn mysql_fk_navigation_stops_unless_the_regular_table_is_visible(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = mysql_fk_panel(cx, executed.clone(), false);
        let temporary = "CREATE TEMPORARY TABLE `ORG` (`ID` int)";
        let answers = [
            (CellValue::text(temporary), "a temporary table hides"),
            (
                CellValue::Bytes(temporary.as_bytes().into()),
                "a temporary table hides",
            ),
            (CellValue::Null, "is unavailable"),
        ];
        let expect_refusal = |vcx: &mut VisualTestContext, reason: &str| {
            let before = executed.statements().len();
            go_to_reference(&panel, vcx);
            wait_until_idle(&panel, vcx);
            let statements = executed.statements();
            assert_eq!(statements.len(), before + 1, "the row must not be read");
            assert_eq!(statements[before].sql, MYSQL_TABLE_CHECK);
            panel.read_with(vcx, |panel, _| {
                assert!(
                    matches!(&panel.status, RunStatus::Error(err) if err.contains(reason)),
                    "unexpected status for '{reason}'"
                );
                let entry = panel.output_log.last().expect("log entry");
                assert_eq!(entry.sql, MYSQL_TABLE_CHECK);
                assert!(matches!(entry.status, OutputLogStatus::Error(_)));
                assert_eq!(panel.result_tabs[0].title, "dbo.OBOP_ORDER");
                assert!(panel.result_tabs[0].back.is_empty());
            });
        };
        for (definition, reason) in answers {
            executed.set_query_result_for_sql(MYSQL_TABLE_CHECK, table_definition(definition));
            expect_refusal(vcx, reason);
        }
        executed.set_query_error_for_sql(MYSQL_TABLE_CHECK, "SHOW command denied");
        expect_refusal(vcx, "SHOW command denied");
    }

    #[gpui_kit::test]
    fn cancelling_the_mysql_table_check_stops_fk_navigation(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = mysql_fk_panel(cx, executed.clone(), false);
        executed.set_wait_for_cancel(true);

        go_to_reference(&panel, vcx);
        settle(vcx, |_| executed.statements().len() == 2);
        let check = executed.statements()[1].clone();
        assert_eq!(check.sql, MYSQL_TABLE_CHECK);
        panel.update(vcx, |panel, cx| panel.cancel_query(cx));
        assert!(check.cancel.expect("token").is_cancelled());
        wait_until_idle(&panel, vcx);
        vcx.run_until_parked();

        assert_eq!(executed.statements().len(), 2);
        panel.read_with(vcx, |panel, _| {
            let entry = panel.output_log.last().expect("log entry");
            assert_eq!(entry.sql, MYSQL_TABLE_CHECK);
            assert!(matches!(entry.status, OutputLogStatus::Cancelled));
            assert!(matches!(panel.status, RunStatus::Cancelled));
            assert_eq!(panel.result_tabs[0].title, "dbo.OBOP_ORDER");
        });
    }

    #[gpui_kit::test]
    fn read_only_mysql_fk_navigation_needs_no_table_check(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let (panel, vcx) = mysql_fk_panel(cx, executed.clone(), true);

        go_to_reference(&panel, vcx);
        wait_until_idle(&panel, vcx);

        let statements = executed.statements();
        assert_eq!(statements.len(), 2);
        assert!(statements[1].sql.contains("FROM `dbo`.`ORG`"));
    }

    #[gpui_kit::test]
    fn refused_mysql_fk_navigation_keeps_pending_forward_edits(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        let regular = CellValue::text("CREATE TABLE `ORG` (`ID` int)");
        executed.set_query_result_for_sql(MYSQL_TABLE_CHECK, table_definition(regular));
        let (panel, vcx) = mysql_fk_panel(cx, executed.clone(), false);
        go_to_reference(&panel, vcx);
        wait_until_idle(&panel, vcx);
        select_grid_cell(&panel, vcx, 0, 2);
        panel.update(vcx, |panel, cx| {
            panel
                .table
                .set_selected_cell_null(cx)
                .expect("name column is nullable");
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.go_back(window, cx));
        });
        vcx.run_until_parked();

        let temporary = CellValue::text("CREATE TEMPORARY TABLE `ORG` (`ID` int)");
        executed.set_query_result_for_sql(MYSQL_TABLE_CHECK, table_definition(temporary));
        let before = executed.statements().len();
        go_to_reference(&panel, vcx);
        assert_eq!(executed.statements().len(), before, "the dialog must ask");
        vcx.update(|window, cx| window.render_frame(cx));
        click_id(vcx, "sql-discard-forward-edits");
        settle(vcx, |_| executed.statements().len() == before + 1);
        wait_until_idle(&panel, vcx);

        assert_eq!(executed.statements().len(), before + 1);
        panel.read_with(vcx, |panel, cx| {
            let tab = &panel.result_tabs[0];
            assert!(matches!(panel.status, RunStatus::Error(_)));
            assert_eq!(tab.title, "dbo.OBOP_ORDER");
            assert!(tab.back.is_empty());
            assert_eq!(tab.forward.len(), 1);
            assert_eq!(tab.forward[0].table.pending_edit_count(cx), 1);
        });
    }

    #[gpui_kit::test]
    fn missing_open_session_falls_back_to_the_base_provider(cx: &mut TestAppContext) {
        let executed = Arc::new(Executed::default());
        executed.set_sessions_enabled(false);
        let (panel, vcx) = ready_panel(cx, executed.clone());

        let statement = run_sql_statement(&panel, vcx, &executed, "SELECT 1");
        assert_eq!(statement.session_id, BASE_SESSION_ID);
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.result_tabs.len()),
            1,
            "fallback queries must still produce normal results"
        );
        let again = run_sql_statement(&panel, vcx, &executed, "SELECT 2");
        assert_eq!(again.session_id, BASE_SESSION_ID);
    }
}
