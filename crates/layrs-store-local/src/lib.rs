//! Durable local metadata and content-addressed storage for Layrs.
//!
//! This crate owns the on-disk `.layrs` Store: the native SCM format in
//! [`scm_v1`], checkout projections and the bounded download cache.

pub mod anchored_export;
pub mod download_cache;
mod error;
mod layout;
mod lock;
pub mod perf;
pub mod projection;
pub mod scm_v1;
pub use secure_fs::{private_spool_file, reserve_descriptors};
mod secure_fs;

/// The CPUs this process may use, asked once: on Linux each question reads
/// every cgroup file above the process again.
pub(crate) fn parallelism() -> usize {
    static CPUS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CPUS.get_or_init(|| std::thread::available_parallelism().map_or(4, |n| n.get()))
}

pub use error::{StoreError, StoreResult};
pub use lock::SessionMode;
