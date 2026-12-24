//! [`CompletionProvider`] adapter for the SQL editor.
//!
//! The editor popup is fed from the pure engine in [`super::sql_snippets`]:
//! snippets, the tables the [`ConnectionManager`] has already loaded and a
//! list of SQL keywords. Candidates are computed synchronously, so opening the
//! popup never starts a connection or touches the network.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::input::{CompletionProvider, Rope, RopeExt};
use gpui_kit::{App, Task, WeakEntity, Window};
use kestrel_core::{ColumnMeta, TableRef};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit,
    CompletionTriggerKind, Range as LspRange, TextEdit,
};
use uuid::Uuid;

use crate::connections::{ConnectionManager, Loadable, TableKey};
use crate::panels::sql_snippets::{self, CandidateKind, ColumnCandidateSource, SqlDialect};

/// Database the SQL console currently runs on, shared with the completion provider.
///
/// The provider reads it while completion runs, when the panel entity is already borrowed, so it
/// is a plain shared cell instead of an entity reference.
pub type ActiveDatabase = Rc<RefCell<Option<String>>>;

/// Snippet bodies offered by the last completion request.
///
/// The popup always leaves the caret at the end of the inserted text, but a
/// template's `$0` marker may sit earlier (for example `selw`). The adapter
/// records every offered body here and the panel consumes the entry once the
/// edit arrives, so it can rewind the caret to the marker.
#[derive(Debug, Default)]
pub struct SnippetRewind {
    offered: RefCell<Vec<(String, usize)>>,
}

impl SnippetRewind {
    /// Records `text` with the caret offset its `$0` marker produced.
    ///
    /// Templates whose caret is already at the end of the body need no rewind
    /// and are not recorded.
    pub fn remember(&self, text: &str, caret: usize) {
        if caret >= text.len() {
            return;
        }

        let mut offered = self.offered.borrow_mut();
        if offered.iter().any(|(body, _)| body == text) {
            return;
        }
        offered.push((text.to_string(), caret));
    }

    /// Forgets every recorded body.
    pub fn clear(&self) {
        self.offered.borrow_mut().clear();
    }

    /// The caret offset for `inserted`, when it is a body offered by the popup.
    ///
    /// The entry is consumed so a later identical edit does not rewind again.
    pub fn caret_for(&self, inserted: &str) -> Option<usize> {
        let mut offered = self.offered.borrow_mut();
        let position = offered.iter().position(|(body, _)| body == inserted)?;
        let (_, caret) = offered.remove(position);
        offered.clear();
        Some(caret)
    }
}

/// Completion provider that reads the already-loaded catalog of one connection.
pub struct SqlCompletionProvider {
    connection_id: Uuid,
    connections: WeakEntity<ConnectionManager>,
    rewind: Rc<SnippetRewind>,
    active_database: ActiveDatabase,
    dialect: SqlDialect,
}

impl SqlCompletionProvider {
    /// Creates a provider for the session `connection_id`.
    pub fn new(
        connection_id: Uuid,
        connections: WeakEntity<ConnectionManager>,
        rewind: Rc<SnippetRewind>,
        active_database: ActiveDatabase,
        dialect: SqlDialect,
    ) -> Self {
        Self {
            connection_id,
            connections,
            rewind,
            active_database,
            dialect,
        }
    }

    /// Database of this console, falling back to the connection's primary database.
    fn active_database(&self, cx: &App) -> Option<String> {
        let connections = self.connections.upgrade()?;
        let manager = connections.read(cx);
        self.active_database.borrow().clone().or_else(|| {
            manager
                .primary_database(self.connection_id)
                .map(str::to_string)
        })
    }

    /// Tables the manager has already cached for `database`.
    ///
    /// Only loaded lists are returned: a catalog entry that is still fetching
    /// (or failed) contributes nothing, so completion never waits for I/O.
    /// Tables of other databases are never offered.
    fn loaded_tables(&self, database: &str, cx: &App) -> Vec<TableRef> {
        let Some(connections) = self.connections.upgrade() else {
            return Vec::new();
        };
        let manager = connections.read(cx);
        manager
            .catalog(self.connection_id)
            .map(|catalog| catalog.tables_in_database(database))
            .unwrap_or_default()
    }

    /// Columns already cached for each matched table, read synchronously.
    fn loaded_columns(
        &self,
        database: Option<&str>,
        matched: Vec<(TableRef, Option<String>)>,
        cx: &App,
    ) -> Vec<(TableRef, Option<String>, Vec<ColumnMeta>)> {
        let Some(connections) = self.connections.upgrade() else {
            return Vec::new();
        };
        let manager = connections.read(cx);
        let Some(catalog) = manager.catalog(self.connection_id) else {
            return Vec::new();
        };
        matched
            .into_iter()
            .filter_map(|(table, alias)| {
                let key = TableKey::from_ref(database.map(str::to_string), &table);
                let columns = catalog.columns(&key).and_then(Loadable::data)?.clone();
                Some((table, alias, columns))
            })
            .collect()
    }
}

/// Absolute byte offset where the popup edit for `candidate` starts.
///
/// Snippet and table candidates replace the word being typed. A multiword
/// keyword such as `ORDER BY` replaces the whole phrase (`order b`) instead;
/// its offset is relative to `line` and must be rebased on `line_start`.
fn edit_start(candidate: &sql_snippets::Candidate, line: &str, line_start: usize) -> usize {
    let word_start = line_start + line.len() - sql_snippets::word_suffix_len(line);
    match candidate.kind {
        CandidateKind::Keyword => sql_snippets::keyword_match_start(line, &candidate.label)
            .map(|phrase_start| line_start + phrase_start)
            .unwrap_or(word_start),
        CandidateKind::Snippet
        | CandidateKind::Table
        | CandidateKind::Column
        | CandidateKind::Function => word_start,
    }
}

/// The popup row for one candidate, replacing the word being typed.
fn completion_item(candidate: &sql_snippets::Candidate, range: LspRange) -> CompletionItem {
    CompletionItem {
        label: candidate.label.clone(),
        kind: Some(match candidate.kind {
            CandidateKind::Snippet => CompletionItemKind::SNIPPET,
            CandidateKind::Table => CompletionItemKind::STRUCT,
            CandidateKind::Column => CompletionItemKind::FIELD,
            CandidateKind::Keyword => CompletionItemKind::KEYWORD,
            CandidateKind::Function => CompletionItemKind::FUNCTION,
        }),
        detail: Some(candidate.detail.clone()),
        // Always replace the typed prefix through a text edit: `insert_text`
        // alone would be appended after the word the user already typed.
        text_edit: Some(CompletionTextEdit::Edit(TextEdit {
            range,
            new_text: candidate.insert_text.clone(),
        })),
        ..CompletionItem::default()
    }
}

impl CompletionProvider for SqlCompletionProvider {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        trigger: CompletionContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<CompletionResponse>> {
        // A rewind may only ever be triggered by the latest completion offer.
        self.rewind.clear();

        let offset = offset.min(text.len());
        // Strings and block comments may have been opened on an earlier line,
        // so the engine needs the whole buffer up to the caret.
        let full_text = text.slice(0..text.len()).to_string();
        let before_caret = text.slice(0..offset).to_string();
        if sql_snippets::open_identifier_quote(&before_caret, self.dialect).is_none()
            && sql_snippets::in_string_or_comment(&before_caret)
        {
            return Task::ready(Ok(CompletionResponse::Array(Vec::new())));
        }

        let line = sql_snippets::line_prefix(&before_caret);
        let line_start = offset - line.len();
        let invoked = trigger.trigger_kind == CompletionTriggerKind::INVOKED;
        let database = self.active_database(cx);
        let tables = database
            .as_deref()
            .map(|database| self.loaded_tables(database, cx))
            .unwrap_or_default();
        let references = sql_snippets::referenced_tables(&full_text, offset);
        let matched = sql_snippets::match_referenced_tables(&references, &tables);
        let column_data = self.loaded_columns(database.as_deref(), matched, cx);
        let sources: Vec<ColumnCandidateSource<'_>> = column_data
            .iter()
            .map(|(table, alias, columns)| ColumnCandidateSource {
                table,
                alias: alias.as_deref(),
                columns,
            })
            .collect();
        let candidates = sql_snippets::completion_candidates(
            &full_text,
            offset,
            &tables,
            &sources,
            invoked,
            self.dialect,
        );

        let items = candidates
            .iter()
            .map(|candidate| {
                if matches!(
                    candidate.kind,
                    CandidateKind::Snippet | CandidateKind::Function
                ) && candidate.caret < candidate.insert_text.len()
                {
                    self.rewind
                        .remember(&candidate.insert_text, candidate.caret);
                }
                // A multiword keyword match such as `order b` replaces the
                // whole phrase, not only the trailing word.
                let start = edit_start(candidate, line, line_start);
                completion_item(
                    candidate,
                    LspRange {
                        start: text.offset_to_position(start),
                        end: text.offset_to_position(offset),
                    },
                )
            })
            .collect();

        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        new_text
            .chars()
            .last()
            .is_some_and(|character| character.is_alphanumeric() || character == '_')
    }
}

/// Paints the typed prefix inside a completion label.
pub fn highlight_prefix(query: &str, item: &CompletionItem) -> Vec<Range<usize>> {
    sql_snippets::highlight_prefix(query, &item.label)
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use lsp_types::Position;

    use super::*;

    #[test]
    fn rewind_records_only_bodies_with_an_inner_caret() {
        let rewind = SnippetRewind::default();
        rewind.remember("SELECT * FROM ", 14);
        assert_eq!(rewind.caret_for("SELECT * FROM "), None);

        rewind.remember("SELECT * FROM  WHERE ", 14);
        assert_eq!(rewind.caret_for("SELECT * FROM  WHERE "), Some(14));
        assert_eq!(
            rewind.caret_for("SELECT * FROM  WHERE "),
            None,
            "each offered body is consumed once"
        );
    }

    #[test]
    fn rewind_deduplicates_repeated_requests() {
        let rewind = SnippetRewind::default();
        rewind.remember("SELECT * FROM  WHERE ", 14);
        rewind.remember("SELECT * FROM  WHERE ", 14);
        assert_eq!(rewind.caret_for("SELECT * FROM  WHERE "), Some(14));
    }

    #[test]
    fn rewind_clears_stale_offers() {
        let rewind = SnippetRewind::default();
        rewind.remember("WITH  AS (\n    SELECT *\n    FROM \n)\nSELECT * FROM ", 5);
        rewind.clear();
        assert_eq!(
            rewind.caret_for("WITH  AS (\n    SELECT *\n    FROM \n)\nSELECT * FROM "),
            None
        );
    }

    #[test]
    fn a_multiword_keyword_edit_starts_at_the_phrase_on_any_line() {
        let line = "order b";
        let line_start = "SELECT 1\n".len();
        let candidates = sql_snippets::completion_candidates(
            "SELECT 1\norder b",
            "SELECT 1\norder b".len(),
            &[],
            &[],
            false,
            SqlDialect::Postgres,
        );
        let order_by = candidates
            .iter()
            .find(|candidate| candidate.label == "ORDER BY")
            .expect("ORDER BY is offered");
        assert_eq!(edit_start(order_by, line, line_start), line_start);

        let snippet = sql_snippets::Candidate {
            label: "selw".to_string(),
            detail: String::new(),
            insert_text: "SELECT * FROM  WHERE ".to_string(),
            caret: 14,
            kind: CandidateKind::Snippet,
        };
        assert_eq!(
            edit_start(&snippet, line, line_start),
            line_start + line.len() - 1,
            "plain candidates replace only the trailing word"
        );
    }

    #[test]
    fn function_candidates_are_function_items_and_replace_only_the_typed_word() {
        let sql = "SELECT DATE_TR";
        let candidates = sql_snippets::completion_candidates(
            sql,
            sql.len(),
            &[],
            &[],
            false,
            SqlDialect::Postgres,
        );
        let date_trunc = candidates
            .iter()
            .find(|candidate| candidate.label == "DATE_TRUNC()")
            .expect("DATE_TRUNC() is offered");
        assert_eq!(
            edit_start(date_trunc, sql, 0),
            "SELECT ".len(),
            "functions replace only the trailing word"
        );
        let item = completion_item(
            date_trunc,
            LspRange::new(Position::new(0, 7), Position::new(0, 14)),
        );
        assert_eq!(item.kind, Some(CompletionItemKind::FUNCTION));
        assert_eq!(item.label, "DATE_TRUNC()");
        assert_eq!(
            item.detail.as_deref(),
            Some("DATE_TRUNC(field, source) · Postgres")
        );
        let Some(CompletionTextEdit::Edit(edit)) = item.text_edit else {
            panic!("completion items must use a text edit");
        };
        assert_eq!(edit.new_text, "DATE_TRUNC()");
    }

    #[test]
    fn function_candidates_with_arguments_carry_an_inner_caret_rewind() {
        let sql = "SELECT DATEADD";
        let candidates =
            sql_snippets::completion_candidates(sql, sql.len(), &[], &[], false, SqlDialect::TSql);
        let dateadd = candidates
            .iter()
            .find(|candidate| candidate.label == "DATEADD()")
            .expect("DATEADD() is offered");
        assert!(
            dateadd.caret < dateadd.insert_text.len(),
            "an argument function needs the caret rewound inside its parentheses"
        );
        let rewind = SnippetRewind::default();
        rewind.remember(&dateadd.insert_text, dateadd.caret);
        assert_eq!(rewind.caret_for("DATEADD()"), Some("DATEADD(".len()));
    }

    #[test]
    fn completion_items_carry_a_text_edit_for_the_typed_prefix() {
        let candidate = &sql_snippets::completion_candidates(
            "SELECT * FROM sel",
            "SELECT * FROM sel".len(),
            &[],
            &[],
            false,
            SqlDialect::Postgres,
        )[0];
        let item = completion_item(
            candidate,
            LspRange::new(Position::new(0, 14), Position::new(0, 17)),
        );
        let Some(CompletionTextEdit::Edit(edit)) = item.text_edit else {
            panic!("completion items must use a text edit");
        };
        assert_eq!(
            edit.range,
            LspRange::new(Position::new(0, 14), Position::new(0, 17))
        );
        assert_eq!(edit.new_text, candidate.insert_text);
        assert_eq!(item.insert_text, None);
    }
}
