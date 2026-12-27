//! MySQL and MariaDB `SqlProvider` for Kestrel.
//!
//! The crate is split into small, independently tested pieces:
//!
//! - [`config`] turns a [`kestrel_core::ConnectionProfile`] into driver options.
//! - [`conn`] opens and closes connections, cancels queries and maps driver errors to
//!   [`kestrel_core::CoreError`].
//! - [`decode`] maps text protocol values to [`kestrel_core::CellValue`]s without panicking.
//! - `edit` resolves editable results and applies inline cell edits.
//! - [`metadata`] holds the catalog queries.
//! - [`provider`] implements the connection and SQL capabilities.

pub mod config;
pub mod conn;
pub mod decode;
mod edit;
pub mod metadata;
pub mod provider;

pub use config::{MySqlConfig, build_config};
pub use conn::map_mysql_error;
pub use provider::{MAX_ROWS_LIMIT, MySqlProvider, MySqlProviderFactory};
