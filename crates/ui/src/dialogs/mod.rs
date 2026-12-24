//! Modal dialogs and their pure form logic.

pub mod ai_settings_dialog;
pub mod connection_dialog;
pub mod database_picker_dialog;
pub mod datagrip_import_dialog;
pub mod dbeaver_import_dialog;
pub mod dml_preview_dialog;
pub mod principal_dialog;
pub mod prod_query_confirm_dialog;
pub mod role_dialog;
pub mod service_picker_dialog;

pub use ai_settings_dialog::{AiSettingsDialogView, AiSettingsForm, open_ai_settings_dialog};
pub use connection_dialog::{
    ConnectionDialogView, ConnectionFormData, FieldError, FormField, open_edit_connection_dialog,
    open_new_connection_dialog,
};
pub use database_picker_dialog::{
    DatabasePickerDialogView, DatabasePickerState, open_database_picker_dialog,
};
pub use datagrip_import_dialog::{
    DataGripImportCallback, DataGripImportDialogView, open_datagrip_import_dialog,
    open_datagrip_import_dialog_with_report,
};
pub use dbeaver_import_dialog::{
    DBeaverImportCallback, DBeaverImportDialogView, DBeaverImportState, open_dbeaver_import_dialog,
    open_dbeaver_import_dialog_with_report,
};
pub use dml_preview_dialog::{
    DmlPreviewDialogView, highlight_language, open_dml_preview_dialog, summary_text,
};
pub use principal_dialog::{
    PermissionStateKind, PrincipalDialogView, open_principal_dialog, permission_state_kind,
};
pub use prod_query_confirm_dialog::{
    ProdConfirmLabels, ProdQueryConfirmDialogView, detect_high_risk_warning,
    open_prod_query_confirm_dialog, open_prod_write_confirm_dialog,
    open_prod_write_confirm_dialog_with_labels,
};
pub use role_dialog::{RoleDialogMode, RoleDialogView, RoleFormData, open_role_dialog};
pub use service_picker_dialog::{
    ServicePickerDialogView, ServicePickerImportCallback, ServicePickerState,
    open_service_picker_dialog, open_service_picker_dialog_with_import,
    open_service_picker_dialog_with_imports,
};
