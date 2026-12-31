//! Dockable panels shown in the main workspace.

pub mod bucket_panel;
pub mod cicd_panel;
pub mod connection_panel;
pub mod diagram_panel;
pub mod format_util;
pub mod k8s_terminal_panel;
pub mod kafka_panel;
pub mod kv_panel;
pub mod log_panel;
pub mod mongo_panel;
pub mod object_info_view;
pub mod pdf_preview;
pub mod plan_graph;
pub mod plan_view;
pub mod queue_panel;
pub mod resource_panel;
pub mod result_copy;
pub mod result_edit;
pub mod result_table;
pub mod row_preview;
pub mod sql_completion;
pub mod sql_execution;
pub mod sql_panel;
pub mod sql_snippets;
#[cfg(test)]
pub mod test_support;
pub mod welcome_panel;

pub use bucket_panel::{BucketPanel, BucketPanelEvent};
pub use cicd_panel::{CiCdPanel, CiCdPanelEvent};
pub use connection_panel::{ConnectionPanel, ConnectionPanelEvent};
pub use diagram_panel::{DiagramLoadState, DiagramPanel, DiagramPanelEvent};
pub use k8s_terminal_panel::{
    K8sTerminalEvent, K8sTerminalPanel, K8sTerminalState, TerminalServices,
};
pub use kafka_panel::{KafkaPanel, KafkaPanelEvent};
pub use kv_panel::{KvPanel, KvPanelEvent};
pub use log_panel::{LogPanel, LogPanelEvent, LogSource};
pub use mongo_panel::{MongoPanel, MongoPanelEvent};
pub use object_info_view::{ObjectInfoEvent, ObjectInfoState, ObjectInfoView};
pub use plan_view::PlanView;
pub use queue_panel::{QueuePanel, QueuePanelEvent};
pub use resource_panel::{ResourcePanel, ResourcePanelEvent};
pub use result_copy::{cell_clipboard_text, row_clipboard_tsv};
pub use result_edit::EditBuffer;
pub use result_table::{
    CancelCellEdit, CopyCell, CopyRow, FkAction, FkHandler, FkLink, FkPair, ResultTable,
    ResultTableDelegate, SetCellNull, StartCellEdit,
};
pub use row_preview::{RowPreviewState, RowPreviewView};
pub use sql_panel::{
    PreviewForeignKeyRow, ResultNavigateBack, ResultNavigateForward, ShowObjectInfo, SqlPanel,
    SqlPanelEvent,
};
pub use welcome_panel::WelcomePanel;
