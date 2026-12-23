//! PostgreSQL `SqlProvider` for Kestrel.
//!
//! The crate is split into small, independently tested pieces:
//!
//! - [`config`] turns a [`kestrel_core::ConnectionProfile`] into a `tokio-postgres` configuration.
//! - [`decode`] maps binary result values to [`kestrel_core::CellValue`]s without panicking.
//! - [`numeric`] decodes the binary `NUMERIC` representation with full precision.
//! - [`metadata`] holds the catalog queries used by the table browser.
//! - [`object_info`] maps object-inspection catalog rows.
//! - [`diagram`] maps and assembles ER diagram rows.
//! - [`provider`] implements the connection and SQL capabilities.
//! - [`tls`] builds the rustls connector (ring provider, no OpenSSL, no aws-lc).

pub mod config;
pub mod decode;
pub mod diagram;
pub mod metadata;
pub mod numeric;
pub mod object_info;
pub mod provider;
pub mod sql_admin;
pub mod tls;

pub use config::build_config;
pub use provider::{
    DEFAULT_MAX_ROWS, MAX_ROWS_LIMIT, PostgresProvider, PostgresProviderFactory, map_pg_error,
    map_sqlstate,
};
