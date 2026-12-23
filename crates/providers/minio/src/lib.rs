//! MinIO / S3 compatible [`ObjectStorageProvider`](kestrel_core::ObjectStorageProvider) for
//! Kestrel.
//!
//! Browsing and editing go through [`rust-s3`], configured in path-style mode against the
//! profile's endpoint (`http://host:9000` by default) so it works with MinIO, Ceph RGW and every
//! other path-style S3 server without wildcard DNS.
//!
//! The crate is split into small, independently tested pieces:
//!
//! - [`config`] resolves the endpoint, region and credentials from a profile. The region defaults
//!   to `us-east-1` and can be overridden with a `region:<name>` tag.
//! - [`factory`] implements [`kestrel_core::ProviderFactory`] for
//!   [`kestrel_core::ServiceKind::Minio`].
//! - [`provider`] implements the connection, object storage and thin resource capabilities.
//!
//! Only two operations mutate the server: uploading and deleting objects. Both are rejected on
//! read-only connections before any network I/O.

pub mod config;
pub mod factory;
pub mod provider;

pub use config::{DEFAULT_REGION, MinioConfig, REGION_TAG_PREFIX};
pub use factory::MinioProviderFactory;
pub use provider::{MAX_UPLOAD_BYTES, MinioProvider};
