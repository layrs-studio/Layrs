//! The session that journals a checkout write. The batch is validated first,
//! as its commit will validate it: a write that cannot be recorded never
//! begins. The journal is durable before any checkout path moves.
use super::repository::BatchSession;
use super::staging::Staged;
use super::*;
use rusqlite::Connection;
use std::{cell::RefCell, sync::Mutex};

pub(super) fn recovery_id(write: &CheckoutWrite<'_>) -> io::Result<RecoveryId> {
    let (digest, attempt) = (write.batch.request_digest(), write.attempt.number);
    RecoveryId::parse(format!("recovery:{digest}:attempt:{attempt}")).map_err(error)
}

pub(super) fn owner(write: &CheckoutWrite<'_>) -> String {
    let (transaction, attempt) = (write.batch.transaction_id(), write.attempt.number);
    format!("materializer:{}:{attempt}", transaction.as_str())
}

/// Journals a first checkout: it replaces nothing, and nobody holds its journal
/// while its files are written, however long that takes.
pub(super) fn create(
    write: &CheckoutWrite<'_>,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<()> {
    let _span = crate::perf::span("materialize.session_journal");
    let session = validate(write, sources)?;
    let plan = plan(write, None, Vec::new())?;
    let now_ms = write.faults.lease_time_ms()?;
    let ((), session) = commit(session, |journal| journal.create(&plan, now_ms))?;
    finish(session)
}

/// Journals, under a lease, the write that will install `staged`. The caller
/// makes the journal durable: by `finish`, or `hold` when `held`.
pub(super) fn create_and_claim(
    write: &CheckoutWrite<'_>,
    staged: &Staged<'_>,
    held: bool,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<(RecoveryLease, BatchSession)> {
    let _span = crate::perf::span("materialize.session_journal");
    let session = validate(write, sources)?;
    if held {
        // The commit flushes the WAL.
        synchronous(&session.writer, "FULL")?;
    }
    let plan = plan(
        write,
        Some(write.attempt.folder.clone()),
        evidence(&write.change, staged),
    )?;
    let owner = owner(write);
    let now_ms = write.faults.lease_time_ms()?;
    commit(session, |journal| {
        journal.create_and_claim(&plan, &owner, now_ms)
    })
}

/// Ends the session with a checked checkpoint: the journal is durable.
pub(super) fn finish(session: BatchSession) -> io::Result<()> {
    let database = session.store.layout().sqlite_path();
    sqlite::finish_writer(session.writer, database).map_err(error)
}

/// The session goes on to the metadata commit, whose checkpoint ends it.
pub(super) fn hold(session: BatchSession) -> io::Result<BatchSession> {
    synchronous(&session.writer, "NORMAL")?;
    Ok(session)
}

fn synchronous(writer: &Connection, mode: &str) -> io::Result<()> {
    writer
        .pragma_update(None, "synchronous", mode)
        .map_err(error)
}

fn commit<T>(
    session: BatchSession,
    work: impl FnOnce(&mut NativeRecovery<'_>) -> RecoveryResult<T>,
) -> io::Result<(T, BatchSession)> {
    let BatchSession {
        store,
        writer,
        locked_at_ms,
        validated,
    } = session;
    let mut journal = NativeRecovery::with_writer(&store, writer);
    let written = work(&mut journal).map_err(error)?;
    let writer = journal.into_writer();
    Ok((
        written,
        BatchSession {
            writer,
            store,
            locked_at_ms,
            validated,
        },
    ))
}

fn plan(
    write: &CheckoutWrite<'_>,
    attempt_folder: Option<String>,
    paths: Vec<RecoveryPath>,
) -> io::Result<RecoveryPlan> {
    Ok(RecoveryPlan {
        id: recovery_id(write)?,
        worktree_id: write.worktree.id().clone(),
        batch_digest: write.batch.request_digest().to_string(),
        old_operation: write.worktree.active_operation_id().clone(),
        checkout_root: write.worktree.checkout_root().to_owned(),
        filesystem_identity: write.worktree.filesystem_identity().to_owned(),
        attempt_folder,
        paths,
    })
}

fn evidence(change: &Change<'_>, staged: &Staged<'_>) -> Vec<RecoveryPath> {
    change
        .paths
        .iter()
        .map(|path| RecoveryPath {
            path: (*path).to_owned(),
            evidence: PathEvidence {
                before: change.prior.get(path).cloned(),
                after: change.next.get(path).cloned(),
                staged: staged.get(path).and_then(|leaf| leaf.written.clone()),
            },
        })
        .collect()
}

/// Takes the Store exclusively and validates the batch in a transaction that
/// is rolled back.
fn validate(
    write: &CheckoutWrite<'_>,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<BatchSession> {
    let store = write.store.open_exclusive()?;
    let locked_at_ms = write.faults.lease_time_ms()?;
    let writer = store.begin_session_writer().map_err(error)?;
    writer.execute_batch("BEGIN IMMEDIATE").map_err(error)?;
    let writer = Mutex::new(writer);
    validate_batch(write, &store, &writer, sources)?;
    let writer = writer.into_inner().map_err(error)?;
    writer.execute_batch("ROLLBACK").map_err(error)?;
    Ok(BatchSession {
        writer,
        store,
        locked_at_ms,
        validated: true,
    })
}

fn validate_batch(
    write: &CheckoutWrite<'_>,
    store: &NativeStoreExclusive,
    writer: &Mutex<Connection>,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<()> {
    let cas = NativeCas::open_exclusive(store).map_err(error)?;
    // A writer's reads: positive evidence only.
    let reader = NativeTransactionalScmReader::new(writer, &cas)
        .map_err(error)?
        .with_positive_evidence();
    // A compare-and-swap failure keeps its type. The commit will prepare the
    // batch again too, if others overtook it.
    let again;
    let batch = match repository::precheck_mutations(writer, write.batch) {
        Err(StoreError::CasMismatch { .. }) => {
            again =
                rebase::on_current_references(write.batch, &reader).map_err(io::Error::other)?;
            &again
        }
        checked => checked.map(|()| write.batch).map_err(io::Error::other)?,
    };
    let worktree = reader.get_worktree(write.worktree.id()).map_err(error)?;
    let place = |worktree: &Worktree| {
        (
            worktree.active_operation_id().clone(),
            worktree.checkout_root().to_owned(),
            worktree.filesystem_identity().to_owned(),
        )
    };
    if worktree.as_ref().map(place) != Some(place(&write.worktree)) {
        return Err(error("the Worktree changed since this operation began"));
    }
    let lengths: BTreeMap<_, _> = sources.chunks.iter().cloned().collect();
    let catalog = cas.catalog().map_err(io::Error::other)?;
    let whole = repository::whole_external_chunks(batch, sources.chunks, catalog);
    let read_chunk = RefCell::new(&mut sources.read_chunk);
    let resolve = |id: &ChunkId| {
        let Some(length) = lengths.get(id) else {
            return Ok(None);
        };
        let bytes = read_chunk.borrow_mut()(id)?;
        let corruption = |message: String| StoreError::Corruption { message };
        if bytes.len() as u64 != *length {
            return Err(corruption("prepared chunk length changed".into()));
        }
        Chunk::verified(id, bytes, whole.contains(id))
            .map(Some)
            .map_err(|failure| corruption(failure.to_string()))
    };
    let scope = admission::memo_scope_of(store.store_id(), store.layout().root());
    CompositeAdmissionResolver::bounded(&reader, batch)
        .and_then(|resolver| {
            resolver
                .with_chunk_source(&resolve)
                .with_memo_scope(scope)
                .validate_batch()
        })
        .map_err(error)
}
