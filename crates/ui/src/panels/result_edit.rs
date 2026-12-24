//! Pure inline-edit buffer for the result grid.
//!
//! [`EditBuffer`] stores pending cell edits keyed by `(row_ix, data_col)` and converts them into
//! a validated [`EditBatch`] for the providers. It never touches GPUI state, so the editing rules
//! can be tested headlessly.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kestrel_core::{
    CellEdit, CellValue, CoreError, CoreResult, EditBatch, EditTarget, EditValue, RowEdit,
    TabularResult, build_update, validate_batch,
};

/// Pending cell edits keyed by `(row_ix, data_col)`.
#[derive(Debug, Default, Clone)]
pub struct EditBuffer {
    edits: BTreeMap<(usize, usize), EditValue>,
}

impl EditBuffer {
    /// Records an edit for the cell at `(row, col)`.
    ///
    /// Setting the cell to its original value removes the pending edit so a reverted cell becomes
    /// clean again. Returns whether the cell is dirty after the call.
    pub fn set(&mut self, row: usize, col: usize, original: &CellValue, value: EditValue) -> bool {
        if edit_matches_original(&value, original) {
            self.edits.remove(&(row, col));
            false
        } else {
            self.edits.insert((row, col), value);
            true
        }
    }

    /// Pending edit for `(row, col)`, when the cell is dirty.
    pub fn get(&self, row: usize, col: usize) -> Option<&EditValue> {
        self.edits.get(&(row, col))
    }

    /// Discards every pending edit.
    pub fn revert_all(&mut self) {
        self.edits.clear();
    }

    /// Whether there are no pending edits.
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    /// Number of pending cell edits.
    pub fn count(&self) -> usize {
        self.edits.len()
    }

    /// Whether any cell of `row` has a pending edit.
    pub fn is_row_dirty(&self, row: usize) -> bool {
        self.edits
            .range((row, 0)..=(row, usize::MAX))
            .next()
            .is_some()
    }

    /// Rows with at least one pending edit, in ascending order.
    pub fn dirty_rows(&self) -> BTreeSet<usize> {
        self.edits.keys().map(|&(row, _)| row).collect()
    }

    /// Builds and validates an [`EditBatch`] targeting `target`.
    ///
    /// Edits are grouped by row index in ascending order, and within a row by column index. The
    /// row key is read from `result` at the target's primary-key columns; `old` comes from the
    /// original result and `new` from the pending edit.
    pub fn to_batch(
        &self,
        result: &TabularResult,
        target: Arc<EditTarget>,
        read_only: bool,
    ) -> CoreResult<EditBatch> {
        let mut rows: Vec<RowEdit> = Vec::new();
        let mut current_row: Option<usize> = None;

        for (&(row_ix, col), value) in &self.edits {
            if current_row != Some(row_ix) {
                let row_values = result.rows.get(row_ix).ok_or_else(|| {
                    CoreError::Query(format!("invalid edit: row index {row_ix} is out of bounds"))
                })?;
                let mut key = Vec::with_capacity(target.key.len());
                for &key_col in &target.key {
                    let key_value = row_values.get(key_col).cloned().ok_or_else(|| {
                        CoreError::Query(format!(
                            "invalid edit: key column {key_col} is out of bounds"
                        ))
                    })?;
                    key.push(key_value);
                }
                rows.push(RowEdit {
                    key,
                    cells: Vec::new(),
                });
                current_row = Some(row_ix);
            }

            let old = result
                .rows
                .get(row_ix)
                .and_then(|row| row.get(col))
                .cloned()
                .ok_or_else(|| {
                    CoreError::Query(format!(
                        "invalid edit: cell ({row_ix}, {col}) is out of bounds"
                    ))
                })?;
            if let Some(row) = rows.last_mut() {
                row.cells.push(CellEdit {
                    col,
                    old,
                    new: value.clone(),
                });
            }
        }

        let batch = EditBatch {
            target,
            rows,
            read_only,
        };
        validate_batch(&batch)?;
        Ok(batch)
    }

    /// Renders the preview `UPDATE` SQL for every row in `batch`, separated by blank lines.
    pub fn preview_sql(batch: &EditBatch) -> CoreResult<String> {
        let mut statements = Vec::with_capacity(batch.rows.len());
        for row in &batch.rows {
            statements.push(build_update(&batch.target, row)?.preview_sql());
        }
        Ok(statements.join("\n\n"))
    }

    /// The value a cell should display, copy, or measure while `pending` is present.
    pub fn effective_cell_value(original: &CellValue, pending: Option<&EditValue>) -> CellValue {
        match pending {
            None => original.clone(),
            Some(EditValue::Null) => CellValue::Null,
            Some(EditValue::Text(text)) => CellValue::Text(Arc::clone(text)),
        }
    }
}

/// Whether `value` is equivalent to the original cell value and therefore not an edit.
fn edit_matches_original(value: &EditValue, original: &CellValue) -> bool {
    match value {
        EditValue::Null => matches!(original, CellValue::Null),
        EditValue::Text(text) => {
            !matches!(original, CellValue::Null) && original.to_string() == text.as_ref()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kestrel_core::{
        CellValue, ColumnMeta, Dialect, EditColumn, EditTarget, EditValue, Editability,
        TabularResult, ValueClass,
    };

    use super::EditBuffer;

    fn target() -> Arc<EditTarget> {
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
                    nullable: true,
                    editable: Ok(()),
                    comparable: true,
                }),
            ],
            key: vec![0],
        })
    }

    fn result() -> TabularResult {
        let mut result = TabularResult::new(
            vec![
                ColumnMeta::new("id"),
                ColumnMeta::new("name"),
                ColumnMeta::new("score"),
            ],
            vec![
                vec![
                    CellValue::Int(1),
                    CellValue::text("Alice"),
                    CellValue::Int(10),
                ],
                vec![CellValue::Int(2), CellValue::Null, CellValue::Null],
            ],
        );
        result.editability = Editability::Editable(target());
        result
    }

    #[test]
    fn setting_an_edited_cell_back_to_original_removes_the_edit() {
        let mut edits = EditBuffer::default();
        let original = CellValue::text("Alice");

        assert!(edits.set(0, 1, &original, EditValue::Text(Arc::from("Bob"))));
        assert_eq!(edits.count(), 1);
        assert!(edits.is_row_dirty(0));

        assert!(!edits.set(0, 1, &original, EditValue::Text(Arc::from("Alice"))));
        assert!(edits.is_empty());
        assert_eq!(edits.get(0, 1), None);
        assert!(!edits.is_row_dirty(0));
    }

    #[test]
    fn numeric_original_compares_against_its_string_representation() {
        let mut edits = EditBuffer::default();
        let original = CellValue::Int(10);
        assert!(edits.set(0, 2, &original, EditValue::Text(Arc::from("11"))));
        assert_eq!(edits.count(), 1);
        assert!(!edits.set(0, 2, &original, EditValue::Text(Arc::from("10"))));
        assert!(edits.is_empty());
    }

    #[test]
    fn null_and_empty_text_are_distinct_edits() {
        let mut edits = EditBuffer::default();
        let original = CellValue::Null;

        assert!(!edits.set(1, 1, &original, EditValue::Null));
        assert!(edits.is_empty());

        assert!(edits.set(1, 1, &original, EditValue::Text(Arc::from(""))));
        assert_eq!(edits.get(1, 1), Some(&EditValue::Text(Arc::from(""))));
        assert!(!edits.set(1, 1, &original, EditValue::Null));
        assert!(edits.is_empty());

        let text_original = CellValue::text("");
        assert!(!edits.set(0, 1, &text_original, EditValue::Text(Arc::from(""))));
    }

    #[test]
    fn dirty_rows_count_and_revert() {
        let mut edits = EditBuffer::default();
        let name = CellValue::text("Alice");
        let score = CellValue::Int(10);
        edits.set(1, 1, &CellValue::Null, EditValue::Text(Arc::from("x")));
        edits.set(0, 1, &name, EditValue::Text(Arc::from("Bob")));
        edits.set(0, 2, &score, EditValue::Null);

        assert_eq!(edits.count(), 3);
        assert_eq!(
            edits.dirty_rows().into_iter().collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert!(edits.is_row_dirty(0));
        assert!(edits.is_row_dirty(1));
        assert!(!edits.is_row_dirty(2));

        edits.revert_all();
        assert!(edits.is_empty());
        assert!(!edits.is_row_dirty(0));
    }

    #[test]
    fn effective_cell_value_prefers_the_pending_value() {
        let original = CellValue::text("old");
        assert_eq!(
            EditBuffer::effective_cell_value(&original, None),
            CellValue::text("old")
        );
        assert_eq!(
            EditBuffer::effective_cell_value(&original, Some(&EditValue::Null)),
            CellValue::Null
        );
        assert_eq!(
            EditBuffer::effective_cell_value(&original, Some(&EditValue::Text(Arc::from("new")))),
            CellValue::text("new")
        );
    }

    #[test]
    fn to_batch_groups_rows_and_uses_original_keys() {
        let result = result();
        let mut edits = EditBuffer::default();
        edits.set(1, 1, &CellValue::Null, EditValue::Text(Arc::from("Bob")));
        edits.set(0, 2, &CellValue::Int(10), EditValue::Text(Arc::from("20")));
        edits.set(
            0,
            1,
            &CellValue::text("Alice"),
            EditValue::Text(Arc::from("Alicia")),
        );

        let batch = edits
            .to_batch(&result, target(), false)
            .expect("valid batch");
        assert_eq!(batch.rows.len(), 2);
        assert_eq!(batch.rows[0].key, vec![CellValue::Int(1)]);
        assert_eq!(batch.rows[0].cells.len(), 2);
        assert_eq!(batch.rows[0].cells[0].col, 1);
        assert_eq!(batch.rows[0].cells[0].old, CellValue::text("Alice"));
        assert_eq!(
            batch.rows[0].cells[0].new,
            EditValue::Text(Arc::from("Alicia"))
        );
        assert_eq!(batch.rows[0].cells[1].col, 2);
        assert_eq!(batch.rows[0].cells[1].new, EditValue::Text(Arc::from("20")));
        assert_eq!(batch.rows[1].key, vec![CellValue::Int(2)]);
        assert_eq!(batch.rows[1].cells.len(), 1);
        assert_eq!(batch.rows[1].cells[0].col, 1);
        assert_eq!(batch.rows[1].cells[0].old, CellValue::Null);
    }

    #[test]
    fn to_batch_rejects_validation_errors_and_read_only_batches() {
        let base_result = result();
        let mut edits = EditBuffer::default();
        edits.set(
            0,
            1,
            &CellValue::text("Alice"),
            EditValue::Text(Arc::from("Alicia")),
        );

        assert!(edits.to_batch(&base_result, target(), true).is_err());

        let mut invalid = EditBuffer::default();
        invalid.set(0, 2, &CellValue::Int(10), EditValue::Text(Arc::from("")));
        assert!(invalid.to_batch(&base_result, target(), false).is_err());
        assert!(invalid.to_batch(&result(), target(), true).is_err());
    }

    #[test]
    fn preview_sql_renders_one_update_per_row_in_row_order() {
        let result = result();
        let mut edits = EditBuffer::default();
        edits.set(1, 1, &CellValue::Null, EditValue::Text(Arc::from("Bob")));
        edits.set(
            0,
            1,
            &CellValue::text("Alice"),
            EditValue::Text(Arc::from("Alicia")),
        );
        let batch = edits
            .to_batch(&result, target(), false)
            .expect("valid batch");
        let preview = EditBuffer::preview_sql(&batch).expect("preview sql");

        assert_eq!(
            preview,
            "UPDATE \"public\".\"users\" SET \"name\" = 'Alicia' WHERE \"id\" = '1' AND \"name\" = 'Alice'\n\n\
             UPDATE \"public\".\"users\" SET \"name\" = 'Bob' WHERE \"id\" = '2' AND \"name\" IS NULL"
        );
    }
}
