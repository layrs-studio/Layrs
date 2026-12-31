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
mod rename;
pub use rename::{rename, rename_to_free};
pub mod scm_v1;
#[cfg(unix)]
pub use secure_fs::empty_folder;
pub use secure_fs::{
    keep_freed_memory, keep_standard_handles_private, private_spool_file, reserve_descriptors,
};
mod secure_fs;
mod verified_writer;

/// The CPUs this process may use, asked once: on Linux each question reads
/// every cgroup file above the process again.
pub(crate) fn parallelism() -> usize {
    static CPUS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CPUS.get_or_init(|| std::thread::available_parallelism().map_or(4, |n| n.get()))
}

/// What `work` makes of every item, in order, on a few threads that each take
/// `least` items or more; the first failure in that order.
pub(crate) fn in_parallel<I: Sync, T: Send, E: Send>(
    items: &[I],
    least: usize,
    work: impl Fn(&I) -> Result<T, E> + Sync,
) -> Result<Vec<T>, E> {
    let threads = items.len().div_ceil(least).min(parallelism().min(8));
    if threads <= 1 {
        return items.iter().map(work).collect();
    }
    let work = &work;
    std::thread::scope(|scope| {
        let parts: Vec<_> = items
            .chunks(items.len().div_ceil(threads))
            .map(|part| scope.spawn(move || part.iter().map(work).collect::<Result<Vec<_>, _>>()))
            .collect();
        let mut done = Vec::with_capacity(items.len());
        for part in parts {
            done.extend(
                part.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
            );
        }
        Ok(done)
    })
}

pub use error::{StoreError, StoreResult};
pub use layout::{absolute, create_dir_all_durable};
pub use lock::SessionMode;
