//! Renewal of a journal's lease during the bounded filesystem work it covers.
//! An expired or lost lease is never taken again here: the journal is left for
//! recovery.
use super::*;

const RENEW_EVERY_MS: i64 = 30_000;

/// Ticks run per path and per chunk read: the directory bindings are checked
/// again there this often only, like `NativeStoreOpen::connection()`. They are
/// always checked before staging, in `force()`, by every renewal's exclusive
/// session and at the batch's commit.
const TICK_IDENTITY_RECHECK: std::time::Duration = std::time::Duration::from_millis(250);

pub(super) struct LeaseKeeper<'a> {
    store: &'a BoundStore<'a>,
    pub lease: RecoveryLease,
    faults: &'a dyn MaterializationFaults,
    renewed_at_ms: i64,
    verified_at: Option<std::time::Instant>,
    /// The materialization holds the exclusive Store capability: nobody else
    /// can claim its journal and the lease is not renewed (a renewal would open
    /// the Store again). The metadata commit extends it, then completes the
    /// journal.
    holding: bool,
}

impl<'a> LeaseKeeper<'a> {
    pub fn new(
        store: &'a BoundStore<'a>,
        lease: RecoveryLease,
        faults: &'a dyn MaterializationFaults,
    ) -> Self {
        Self {
            store,
            renewed_at_ms: lease.expires_at_ms - LEASE_MS,
            lease,
            faults,
            verified_at: None,
            holding: false,
        }
    }

    /// See `holding`.
    pub fn holding_store(mut self, holding: bool) -> Self {
        self.holding = holding;
        self
    }

    pub fn tick(&mut self) -> io::Result<()> {
        self.renew(false)
    }

    pub fn force(&mut self) -> io::Result<()> {
        self.renew(true)
    }

    fn renew(&mut self, force: bool) -> io::Result<()> {
        if force
            || self
                .verified_at
                .is_none_or(|at| at.elapsed() >= TICK_IDENTITY_RECHECK)
        {
            self.store.verify()?;
            self.verified_at = Some(std::time::Instant::now());
        }
        // A wall clock set back does not end a lease: no renewal until it has
        // caught up.
        let now = self.faults.lease_time_ms()?;
        if !self.holding && (force || now.saturating_sub(self.renewed_at_ms) >= RENEW_EVERY_MS) {
            let mut session = self.store.open_exclusive()?;
            self.lease = NativeRecovery::new(&mut session)
                .and_then(|mut journal| journal.renew(&self.lease, now))
                .map_err(error)?;
            self.renewed_at_ms = self.lease.expires_at_ms - LEASE_MS;
        }
        Ok(())
    }
}
