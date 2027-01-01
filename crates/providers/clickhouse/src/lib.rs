//! ClickHouse `SqlProvider` for Kestrel.
//!
//! The provider talks to ClickHouse's HTTP interface using the shared `kestrel-provider-http`
//! rustls + ring stack. Modules are split into small, independently tested pieces:
//!
//! - [`config`] resolves a [`kestrel_core::ConnectionProfile`] into an endpoint, TLS policy and
//!   Basic authentication credentials.
//! - [`decode`] maps ClickHouse `JSONCompact` responses to [`kestrel_core::CellValue`]s.
//! - [`metadata`] holds the catalog queries used by the explorer.
//! - [`provider`] implements the connection, SQL and factory traits.

pub mod config;
pub mod decode;
pub mod metadata;
pub mod provider;

pub use config::{ClickHouseConfig, DEFAULT_DATABASE, DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT};
pub use provider::{
    ClickHouseProvider, ClickHouseProviderFactory, DEFAULT_MAX_ROWS, MAX_ROWS_LIMIT,
    map_clickhouse_error,
};
