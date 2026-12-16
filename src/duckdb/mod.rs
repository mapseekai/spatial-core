//! Optional, synchronous vector analysis with DuckDB Spatial.
//!
//! Enable the `duckdb` Cargo feature and provision matching signed `spatial` and
//! `httpfs` extensions before opening a session. Patched Spatial is provisioned
//! from a local repository and signature-checked against the caller's key.
//! Depend on `duckdb = "=1.20001.0"` directly for `duckdb::types::Value`
//! parameters in [`Session::query`] and `duckdb::arrow::record_batch::RecordBatch`
//! in [`Query::for_each_batch`].
//! Run sessions on a blocking thread; SQL is a trusted caller API, not a sandbox.
//! See `docs/DUCKDB.md` for deployment and data contracts.

mod error;
mod output;
mod query;
mod session;
mod source;
mod sql;

pub use error::{Error, Result};
pub use output::FileReport;
pub use query::{Control, Query, QueryReport};
pub use session::{Capabilities, Driver, HttpSecret, S3Secret, Session, SessionConfig};
pub use source::{GeometryColumn, Reader, VectorMetadata, VectorSource};
