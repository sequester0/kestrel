//! Snowflake `SqlProvider` for Kestrel.
//!
//! The provider talks to Snowflake's SQL REST API (`/api/v2/statements`) using the shared
//! `kestrel-provider-http` rustls + ring stack. Modules are split into small, independently tested
//! pieces:
//!
//! - [`config`] resolves a [`kestrel_core::ConnectionProfile`] into an HTTPS endpoint, TLS policy
//!   and key-pair or bearer authentication.
//! - [`auth`] parses PEM RSA keys, computes Snowflake's public-key fingerprint and signs RS256
//!   JWTs with `ring`.
//! - [`decode`] maps SQL API result sets to [`kestrel_core::CellValue`]s.
//! - [`error`] maps Snowflake error codes and HTTP statuses to [`kestrel_core::CoreError`].
//! - [`metadata`] holds the catalog queries used by the explorer.
//! - [`provider`] implements the connection, SQL and factory traits.

pub mod auth;
pub mod config;
pub mod decode;
pub mod error;
pub mod metadata;
pub mod provider;

pub use config::{DEFAULT_PORT, SnowflakeConfig};
pub use provider::{DEFAULT_MAX_ROWS, MAX_ROWS_LIMIT, SnowflakeProvider, SnowflakeProviderFactory};
