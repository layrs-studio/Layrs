//! The one transaction that records a batch.
use super::*;

pub(super) struct BatchTransaction<'t> {
    pub repository: &'t NativeScmRepository,
    pub connection: &'t Mutex<Connection>,
    pub cas: &'t NativeCasWriter<'t>,
    /// The batch asked for, which the receipt names.
    pub submitted: &'t WriteBatch,
    /// The same, on the references as they are now.
    pub batch: &'t WriteBatch,
    pub permit: Option<&'t JournalPermit<'t>>,
    /// When the exclusive Store was taken, on the lease clock.
    pub locked_at_ms: i64,
}

impl BatchTransaction<'_> {
    /// Writes everything but the commit. `admission` is the scope of the
    /// admission memo; none when the session validated the batch already, under
    /// this same exclusive Store.
    ///
    /// The objects were published before: a replay or a refusal leaves them in
    /// the Store, verified and named by nothing, for the collection to remove.
    pub fn apply(
        &self,
        installed: &[InstallOutcome],
        publication: &PackPublication,
        admission: Option<String>,
    ) -> Result<ApplyBatchOutcome> {
        let (repository, batch) = (self.repository, self.batch);
        if let Some(outcome) = receipts::replay(self.connection, self.submitted)? {
            return Ok(outcome);
        }
        repository.hit(RepositoryFaultPoint::AfterReplayCheck)?;
        self.check_checkout_writes()?;
        mutations::precheck(self.connection, batch)?;
        // The batch's pack and loose objects are registered before validation,
        // visible only inside this transaction: the admission resolver reads
        // and rehashes streamed chunks without retaining their bytes in the
        // batch, and any later failure rolls these rows back.
        let horizon = publication::register(
            &*self.connection.lock().map_err(|_| poisoned())?,
            publication,
        )?;
        self.validate(installed, horizon, admission)?;
        repository.hit(RepositoryFaultPoint::AfterValidation)?;
        let guard = self.connection.lock().map_err(|_| poisoned())?;
        self.write_rows(&guard)?;
        repository.hit(RepositoryFaultPoint::BeforeReceipt)?;
        receipts::insert(&guard, self.submitted)?;
        if let Some(JournalPermit { lease, clock, .. }) = self.permit {
            // Read now: a lease that expired while the batch was validated is
            // refused.
            recovery::complete(&guard, lease, clock()?)
                .map_err(|error| native_backend(error.to_string()))?;
        }
        repository.hit(RepositoryFaultPoint::AfterReceiptBeforeCommit)?;
        Ok(ApplyBatchOutcome::Applied {
            request_digest: self.submitted.request_digest(),
        })
    }

    /// A Worktree with an unfinished journal moves only by the batch that the
    /// journal permits, whose lease was live when this one took the exclusive Store.
    /// Nothing could claim it since: it is extended from now, and the
    /// completion later in this transaction checks it at its own time.
    fn check_checkout_writes(&self) -> Result<()> {
        let guard = self.connection.lock().map_err(|_| poisoned())?;
        for mutation in self.batch.mutations() {
            let StoreMutation::WorktreeActiveOperation(change) = mutation else {
                continue;
            };
            let worktree = change.worktree_id();
            if !recovery::is_unfinished(&guard, worktree).map_err(sql_backend)? {
                continue;
            }
            let permitted = match self.permit {
                Some(permit) => recovery::extend_for_batch(
                    &guard,
                    permit.lease,
                    worktree,
                    &permit.batch.to_string(),
                    self.locked_at_ms,
                    wall_time_ms(),
                )
                .map_err(sql_backend)?,
                None => false,
            };
            if !permitted {
                return Err(StoreError::UnfinishedWrite {
                    worktree_id: worktree.clone(),
                });
            }
        }
        Ok(())
    }

    fn validate(
        &self,
        installed: &[InstallOutcome],
        horizon: DurableHorizon,
        admission: Option<String>,
    ) -> Result<()> {
        let _span = crate::perf::span("batch.validate");
        // A writer's reads: positive evidence only; the batch's own records
        // are told from durable ones by reading earlier registrations only.
        let reader = NativeTransactionalScmReader::new(self.connection, self.cas)?
            .with_positive_evidence()
            .with_durable_horizon(horizon);
        // An object this batch just wrote had no registered copy to disagree
        // with.
        let new: HashSet<&StoreObjectId> = installed
            .iter()
            .filter(|outcome| !outcome.existed)
            .map(|outcome| &outcome.object_id)
            .collect();
        entities::ensure_immutables(&reader, self.batch, &new)?;
        match admission {
            Some(scope) => CompositeAdmissionResolver::bounded(&reader, self.batch)?
                .with_memo_scope(scope)
                .validate_batch(),
            None => Ok(()),
        }
    }

    fn write_rows(&self, connection: &Connection) -> Result<()> {
        let _span = crate::perf::span("batch.insert_rows");
        let (repository, batch, cas) = (self.repository, self.batch, self.cas.reader());
        entities::insert_products(connection, batch)?;
        repository.hit(RepositoryFaultPoint::AfterObjects)?;
        entities::insert_entities(connection, batch)?;
        repository.hit(RepositoryFaultPoint::AfterEntitiesAndProjections)?;
        let catalog = RegisteredCatalog::load(connection, cas).map_err(cas_backend)?;
        publication::admit(connection, batch, &catalog)?;
        repository.hit(RepositoryFaultPoint::AfterAdmissions)?;
        mutations::apply(connection, batch, repository)?;
        super::super::references::check_batch(
            connection,
            batch,
            |id| catalog.contains(id).map_err(cas_backend),
            |id| {
                let manifests = catalog.file_manifests(id).map_err(cas_backend)?;
                Ok(!manifests.is_empty())
            },
            |code, id| history::holds(&catalog, cas, code, id),
        )
    }
}
