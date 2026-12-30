//! Bounded Store acquisition only. No prepared batch is retried by this module.
use super::{NativeStoreError, NativeStoreExclusive, NativeStoreOpen};
use std::{
    fmt, io,
    path::Path,
    time::{Duration, Instant},
};

/// How long a command waits for the others.
pub(super) const ORDINARY_WAIT: Duration = Duration::from_secs(60);
/// A maintenance pass gives way sooner: another one comes.
pub(super) const SHORT_WAIT: Duration = Duration::from_secs(5);
const INITIAL_BACKOFF: Duration = Duration::from_millis(2);

/// `ORDINARY_WAIT`, a command's budget to take the Store. Debug builds can
/// shorten it (`LAYRS_TEST_ACQUISITION_MS`): a test of a write refused while
/// another session holds the Store need not wait a minute.
pub(super) fn ordinary_wait() -> Duration {
    #[cfg(debug_assertions)]
    {
        static WAIT: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
        if let Some(wait) = *WAIT.get_or_init(|| {
            std::env::var("LAYRS_TEST_ACQUISITION_MS")
                .ok()
                .and_then(|value| value.parse().ok())
                .map(Duration::from_millis)
        }) {
            return wait;
        }
    }
    ORDINARY_WAIT
}
const MAX_BACKOFF: Duration = Duration::from_millis(50);

/// Ordinary facade reads may wait for a legitimate full acceptance. Each raw
/// open attempts full format/boundary validation; schema checks run once the
/// lock is acquired. Callers check their expected binding tokens on that
/// acquired capability, including Store ID and root/metadata identities.
pub fn open_for_read_with_retry(
    root: impl AsRef<Path>,
) -> Result<NativeStoreOpen, NativeStoreError> {
    acquire("Store read", ordinary_wait(), || super::open(root.as_ref()))
}

pub(super) fn open_exclusive_with_retry(
    root: &Path,
) -> Result<NativeStoreExclusive, NativeStoreError> {
    acquire("Store write", ordinary_wait(), || {
        super::open_exclusive(root)
    })
}

#[derive(Debug)]
struct AcquisitionTimeout {
    stage: &'static str,
    budget: Duration,
    elapsed: Duration,
    attempts: u64,
    contention: NativeStoreError,
}

impl fmt::Display for AcquisitionTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "other commands have kept the project busy for {} seconds: run this one again \
             ({}, budget={}ms, attempts={}: {})",
            self.elapsed.as_secs(),
            self.stage,
            self.budget.as_millis(),
            self.attempts,
            self.contention
        )
    }
}
impl std::error::Error for AcquisitionTimeout {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.contention)
    }
}

/// `acquire`, `None` when the Store stayed busy for the whole budget.
pub(super) fn acquire_unless_busy<T>(
    stage: &'static str,
    budget: Duration,
    attempt: impl FnMut() -> Result<T, NativeStoreError>,
) -> Result<Option<T>, NativeStoreError> {
    match acquire(stage, budget, attempt) {
        Err(NativeStoreError::Io(error)) if error.kind() == io::ErrorKind::TimedOut => Ok(None),
        acquired => acquired.map(Some),
    }
}

pub(super) fn acquire<T>(
    stage: &'static str,
    budget: Duration,
    mut attempt: impl FnMut() -> Result<T, NativeStoreError>,
) -> Result<T, NativeStoreError> {
    #[cfg(test)]
    let budget = tests::budget_for_test(stage, budget);
    let started = Instant::now();
    let mut attempts = 0;
    let mut backoff = INITIAL_BACKOFF;
    loop {
        attempts += 1;
        let contention = match attempt() {
            Ok(value) => return Ok(value),
            Err(
                error @ NativeStoreError::Lock(
                    crate::StoreError::LockBusy(_) | crate::StoreError::ReentrantLock(_),
                ),
            ) => error,
            Err(error) => return Err(error),
        };
        let elapsed = started.elapsed();
        if elapsed < budget {
            // A failed attempt owns no Store capability while it sleeps.
            std::thread::sleep(backoff.min(budget - elapsed));
        }
        let elapsed = started.elapsed();
        if elapsed >= budget {
            return Err(NativeStoreError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                AcquisitionTimeout {
                    stage,
                    budget,
                    elapsed,
                    attempts,
                    contention,
                },
            )));
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

#[cfg(test)]
#[path = "acquisition_tests.rs"]
mod tests;
