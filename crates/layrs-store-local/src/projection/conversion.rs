//! Explicit copy conversion. No source SQL, marker, history, or checkout is rewritten.
use super::*;
use crate::{lock::StoreLock, secure_fs::PinnedDirectory};
use layrs_core::scm::{FileId, canonical_json};
use rusqlite::{Connection, params};
use std::{
    collections::BTreeMap,
    io::{Read, Seek, SeekFrom},
    time::Duration,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversionReceipt {
    pub source_checkout: PathBuf,
    pub source_identity: ProjectionIdentity,
    pub source_marker: Vec<u8>,
    pub source_database_digest: String,
    pub source_generation: u64,
    pub source_projection_digest: String,
    pub imported_capture_count: u64,
    pub imported_capture_head: Option<String>,
    pub checkout_digest: String,
    pub publication_history_digest: String,
    pub destination_identity: ProjectionIdentity,
    pub source_retained: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionPoint {
    DestinationCreated,
    DatabaseCopied,
    ContentInstalled,
    CheckoutCopied,
    BeforeReady,
    ReadyRegistered,
}
pub trait ConversionFaults {
    fn check(&self, point: ConversionPoint) -> io::Result<()>;
}
pub struct NoConversionFaults;
impl ConversionFaults for NoConversionFaults {
    fn check(&self, _: ConversionPoint) -> io::Result<()> {
        Ok(())
    }
}

fn database_digest(file: &std::fs::File) -> Result<String> {
    let mut input = file;
    input.seek(SeekFrom::Start(0))?;
    let mut hash = blake3::Hasher::new();
    hash.update(b"layrs-projection-import-database-v1\0");
    let mut buffer = [0u8; 65536];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hash.finalize().to_hex().to_string())
}
fn receipt(
    source: &ProjectionStore,
    access: &format::Access,
    destination: ProjectionIdentity,
) -> Result<ConversionReceipt> {
    require_unshared(source)?;
    database::require_mutable(&access.connection)?;
    let state = database::current(&access.connection)?;
    let scan = capture::scan::scan(source, &access.connection, &state.snapshot, false)?;
    let count: u64 =
        access
            .connection
            .query_row("SELECT COUNT(*) FROM projection_captures", [], |r| r.get(0))?;
    let mut head = None;
    for n in 1..=count {
        head = Some(capture::storage::load(&access.connection, source, n)?.digest);
    }
    for n in 0..=state.generation {
        offline::snapshot_at(&access.connection, n, None)?;
    }
    namespace::verify_history(&access.connection, source)?;
    refresh::verify_history(&access.connection)?;
    restore::verify_history(&access.connection, source)?;
    rebase::verify_history(&access.connection, source)?;
    let mut q=access.connection.prepare("SELECT sequence,request_digest,receipt_digest FROM projection_publications ORDER BY sequence")?;
    let rows = q
        .query_map([], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for row in &rows {
        publication::storage::completed_record(&access.connection, source, row.0)?;
    }
    Ok(ConversionReceipt {
        source_checkout: source.root.clone(),
        source_identity: source.identity().clone(),
        source_marker: source.marker.bytes()?,
        source_database_digest: database_digest(&access.held.database.file)?,
        source_generation: state.generation,
        source_projection_digest: state.digest,
        imported_capture_count: count,
        imported_capture_head: head,
        checkout_digest: shared::digest(&scan.files)?,
        publication_history_digest: shared::digest(&rows)?,
        destination_identity: destination,
        source_retained: true,
    })
}

pub(super) fn provenance(
    c: &Connection,
    store: &ProjectionStore,
) -> Result<Option<ConversionReceipt>> {
    let Some(expected) = &store.marker.import_digest else {
        return Ok(None);
    };
    let (digest,payload):(String,Vec<u8>)=c.query_row("SELECT digest,payload FROM projection_imports WHERE singleton=1 AND length(payload)<=16777216",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let value: ConversionReceipt = serde_json::from_slice(&payload).map_err(invalid)?;
    if digest != *expected
        || shared::digest(&value)? != digest
        || canonical_json(&value).map_err(invalid)? != payload
        || value.destination_identity != *store.identity()
        || !value.source_retained
    {
        return Err(invalid("import provenance mismatch"));
    }
    let marker: format::Marker = serde_json::from_slice(&value.source_marker).map_err(invalid)?;
    marker.validate()?;
    if marker.identity != value.source_identity
        || marker.bytes()? != value.source_marker
        || marker.shared.is_some()
    {
        return Err(invalid("import source identity mismatch"));
    }
    let state = offline::snapshot_at(
        c,
        value.source_generation,
        Some(&value.source_projection_digest),
    )?;
    let initial = offline::snapshot_at(c, 0, None)?;
    if initial.digest != marker.initial_snapshot_digest
        || state.generation != value.source_generation
    {
        return Err(invalid("import base boundary mismatch"));
    }
    if value.imported_capture_count > 0 {
        let digest: String = c.query_row(
            "SELECT digest FROM projection_captures WHERE sequence=?1",
            [value.imported_capture_count],
            |r| r.get(0),
        )?;
        if Some(digest) != value.imported_capture_head {
            return Err(invalid("import capture boundary changed"));
        }
    } else if value.imported_capture_head.is_some() {
        return Err(invalid("empty imported history has a head"));
    }
    let mut q = c.prepare("SELECT sequence,request_digest,receipt_digest FROM projection_publications WHERE sequence<=?1 ORDER BY sequence")?;
    let imported_receipts = q
        .query_map([value.imported_capture_count], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if shared::digest(&imported_receipts)? != value.publication_history_digest {
        return Err(invalid(
            "imported publication prefix differs from source provenance",
        ));
    }
    Ok(Some(value))
}

/// A checkout that a conversion makes opens once its source is copied whole.
pub(super) fn require_accepted(c: &Connection, store: &ProjectionStore) -> Result<()> {
    if store.marker.import_digest.is_none() {
        return Ok(());
    }
    let ready: bool = c.query_row(
        "SELECT ready FROM projection_conversion WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    if !ready {
        return Err(invalid("conversion pending; source is retained"));
    }
    provenance(c, store).map(drop)
}

fn require_unshared(store: &ProjectionStore) -> Result<()> {
    if store.marker.shared.is_some() {
        return Err(invalid(
            "conversion requires a partial checkout outside any family",
        ));
    }
    Ok(())
}
pub(super) fn validate_capture_identity(
    c: &Connection,
    store: &ProjectionStore,
    patch: &CapturedPatch,
) -> Result<()> {
    if let Some(import) = provenance(c, store)? {
        if patch.sequence <= import.imported_capture_count {
            if patch.identity != import.source_identity
                || patch.projection_generation > import.source_generation
            {
                return Err(invalid("imported capture escaped provenance boundary"));
            }
            return Ok(());
        }
    }
    if patch.identity != *store.identity() {
        return Err(invalid("capture Worktree identity mismatch"));
    }
    Ok(())
}
pub(super) fn imported(c: &Connection, store: &ProjectionStore, sequence: u64) -> Result<bool> {
    Ok(provenance(c, store)?.is_some_and(|p| sequence > 0 && sequence <= p.imported_capture_count))
}

/// Connection-local dispatch also used by bounded SQL qualification. Physical
/// access remains the caller's responsibility, including ordinary family gates.
pub(super) fn imported_publication_record(
    c: &Connection,
    store: &ProjectionStore,
    sequence: u64,
) -> Result<Option<(ProjectionIdentity, CompletedPublication)>> {
    let Some(p) = provenance(c, store)? else {
        return Ok(None);
    };
    if sequence == 0 || sequence > p.imported_capture_count {
        return Ok(None);
    }
    Ok(publication::storage::completed_record(c, store, sequence)?
        .map(|(v, _)| (p.source_identity, v)))
}

impl ProjectionStore {
    /// Read-only: a checkout that a conversion accepts is outside any family and
    /// has nothing pending.
    pub fn open_conversion_source(checkout_root: impl AsRef<Path>) -> Result<Self> {
        let root = std::path::absolute(checkout_root)?;
        let marker = format::read_marker(&root)?;
        let store = Self { root, marker };
        require_unshared(&store)?;
        let access = format::access(&store, SessionMode::Shared)?;
        access.run(|access: &mut format::Access| -> Result<()> {
            database::require_mutable(&access.connection)?;
            access.verify()
        })?;
        Ok(store)
    }
    pub fn is_imported_capture(&self, sequence: u64) -> Result<bool> {
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|access: &mut format::Access| -> Result<_> {
            imported(&access.connection, self, sequence)
        })
    }
    pub fn require_publishable_capture(&self, sequence: u64) -> Result<()> {
        if self.is_imported_capture(sequence)? {
            Err(invalid(
                "imported_capture_not_publishable: create a destination capture first",
            ))
        } else {
            Ok(())
        }
    }
    pub fn imported_publication(
        &self,
        sequence: u64,
    ) -> Result<Option<(ProjectionIdentity, CompletedPublication)>> {
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|access: &mut format::Access| -> Result<_> {
            imported_publication_record(&access.connection, self, sequence)
        })
    }
    pub fn convert_into_family(
        &self,
        family: &PartialStoreFamily,
        destination: impl AsRef<Path>,
        worktree_id: WorktreeId,
    ) -> Result<(ProjectionStore, ConversionReceipt)> {
        self.convert_into_family_with_faults(family, destination, worktree_id, &NoConversionFaults)
    }
    pub fn convert_into_family_with_faults(
        &self,
        family: &PartialStoreFamily,
        destination: impl AsRef<Path>,
        worktree_id: WorktreeId,
        faults: &dyn ConversionFaults,
    ) -> Result<(ProjectionStore, ConversionReceipt)> {
        let destination = std::path::absolute(destination)?;
        if destination.starts_with(&self.root)
            || self.root.starts_with(&destination)
            || std::fs::read_dir(&destination)?.next().is_some()
        {
            return Err(invalid("conversion requires a separate empty destination"));
        }
        if family.identity().space_id != self.identity().space_id
            || family.identity().origin != self.identity().origin
            || family.identity().principal_id != self.identity().principal_id
            || worktree_id == self.identity().worktree_id
        {
            return Err(invalid(
                "conversion identity context or fresh Worktree requirement mismatch",
            ));
        }
        let source_access = format::access(self, SessionMode::Exclusive)?;
        source_access.run(|source_access: &mut format::Access| -> Result<_> {
            let identity = ProjectionIdentity {
                store_id: family.identity().store_id.clone(),
                worktree_id,
                space_id: family.identity().space_id.clone(),
                origin: family.identity().origin.clone(),
                principal_id: family.identity().principal_id.clone(),
            };
            let proof = receipt(self, source_access, identity.clone())?;
            let initial = offline::snapshot_at(&source_access.connection, 0, None)?;
            let selection = selection::at(&source_access.connection, 0)?;
            let target = format::create_shared(
                &destination,
                family,
                identity.worktree_id,
                initial.snapshot,
                &selection,
                Some(shared::digest(&proof)?),
                &NoCreationFaults,
            )?;
            faults.check(ConversionPoint::DestinationCreated)?;
            convert(self, source_access, target, proof, faults)
        })
    }
    pub fn resume_conversion_into(
        &self,
        destination: impl AsRef<Path>,
    ) -> Result<(ProjectionStore, ConversionReceipt)> {
        let root = std::path::absolute(destination)?;
        let marker = format::read_marker(&root)?;
        if marker.shared.is_none() || marker.import_digest.is_none() {
            return Err(invalid("destination has no recognizable conversion intent"));
        }
        let source_access = format::access(self, SessionMode::Exclusive)?;
        source_access.run(|source_access: &mut format::Access| -> Result<_> {
            let proof = receipt(self, source_access, marker.identity.clone())?;
            if marker.import_digest.as_deref() != Some(shared::digest(&proof)?.as_str()) {
                return Err(invalid(
                    "conversion source changed; retained source and destination require inspection",
                ));
            }
            convert(
                self,
                source_access,
                ProjectionStore { root, marker },
                proof,
                &NoConversionFaults,
            )
        })
    }
}

fn convert(
    source: &ProjectionStore,
    source_access: &format::Access,
    target: ProjectionStore,
    proof: ConversionReceipt,
    faults: &dyn ConversionFaults,
) -> Result<(ProjectionStore, ConversionReceipt)> {
    let held = format::Held::open(&target, SessionMode::Exclusive)?;
    held.lease()?.registered_state(&target.marker)?;
    let mut conversion = Conversion {
        connection: copy_database(source, source_access, &held, &proof)?,
        held,
        source,
        source_access,
        target,
        proof,
    };
    if conversion.is_accepted()? {
        // Private acceptance may have committed just before registry publication
        // or the caller's response failed. Never allocate or copy again here.
        retention::fsck(&conversion.connection, &conversion.target)?;
        return conversion.publish(&NoConversionFaults);
    }
    faults.check(ConversionPoint::DatabaseCopied)?;
    let state = database::current(&source_access.connection)?;
    let files =
        capture::scan::scan(source, &source_access.connection, &state.snapshot, false)?.files;
    let captured = conversion.captured()?;
    let reservation = conversion.reserve(&captured, &files)?;
    for file in &captured {
        conversion.install_captured(file, &reservation)?;
    }
    faults.check(ConversionPoint::ContentInstalled)?;
    let from = PinnedDirectory::open(&source.root)?;
    let to = PinnedDirectory::open(&conversion.target.root)?;
    for (path, file) in &files {
        if let Some(file) = file {
            let input = from.open_relative_file(Path::new(path))?;
            copy_checkout_file(input.file(), &to, path, file)?;
            conversion.install_checkout(input.file(), file, &reservation)?;
        }
    }
    faults.check(ConversionPoint::CheckoutCopied)?;
    conversion.verify_copy(&state.snapshot)?;
    faults.check(ConversionPoint::BeforeReady)?;
    conversion.accept()?;
    conversion.publish(faults)
}

/// Makes the private database of the member `held`: the one of the source, with
/// the member's identity and the `proof` of where it comes from.
fn copy_database(
    source: &ProjectionStore,
    source_access: &format::Access,
    held: &format::Held,
    proof: &ConversionReceipt,
) -> Result<Connection> {
    let target = &held.store;
    let read = held.connect(false)?;
    // An interruption between the SQLite backup and the transaction that gives
    // the copy its own identity leaves an exact copy of the source: resumable.
    let source_copy: bool = read.query_row(
        "SELECT EXISTS(SELECT 1 FROM projection_meta WHERE identity=?1)",
        [source.marker.bytes()?],
        |r| r.get(0),
    )?;
    let owner = if source_copy { source } else { target };
    database::validate(&read, &owner.marker)?;
    drop(read);
    held.verify()?;
    let mut c = held.connect(true)?;
    let imported = !source_copy
        && c.query_row("SELECT EXISTS(SELECT 1 FROM projection_imports)", [], |r| {
            r.get::<_, bool>(0)
        })?;
    if !imported {
        rusqlite::backup::Backup::new(&source_access.connection, &mut c)?.run_to_completion(
            128,
            Duration::from_millis(1),
            None,
        )?;
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(retention::SQL)?;
        tx.execute(
            "UPDATE projection_meta SET identity=?1 WHERE singleton=1",
            [target.marker.bytes()?],
        )?;
        let bytes = canonical_json(proof).map_err(invalid)?;
        tx.execute(
            "INSERT INTO projection_imports VALUES(1,?1,?2)",
            params![shared::digest(proof)?, bytes],
        )?;
        tx.execute("INSERT INTO projection_conversion VALUES(1,?1,0)", [bytes])?;
        tx.commit()?;
    }
    database::validate(&c, &target.marker)?;
    if provenance(&c, target)?.as_ref() != Some(proof) {
        return Err(invalid("conversion provenance differs"));
    }
    Ok(c)
}

/// Writes a file of the source at `path` below `to`, or checks the one an
/// interrupted conversion left there.
fn copy_checkout_file(
    mut input: &std::fs::File,
    to: &PinnedDirectory,
    path: &str,
    expected: &CapturedFile,
) -> Result<()> {
    let (parent, name) = to.components_to_parent(Path::new(path))?;
    match parent.open_file(&name) {
        Ok(existing) => {
            if file::hash(existing.file(), expected.bytes)? != expected.file_id {
                return Err(invalid(
                    "conversion destination differs; no overwrite performed",
                ));
            }
            return Ok(());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut out = parent.create_file(&name)?;
    let mut writer = install::files::FileWriter::new(out.file_mut(), expected.bytes);
    io::copy(&mut input, &mut writer)?;
    if writer.finish(&expected.file_id)? != expected.bytes {
        return Err(invalid("conversion checkout changed"));
    }
    install::files::set_mode(out.file(), expected.executable)?;
    out.file().sync_all()?;
    Ok(parent.sync()?)
}

/// A conversion whose member has its database. What it copies next is in the
/// family's content before a claim names it, so each step may run again.
struct Conversion<'a> {
    // Closed before the locks are released.
    connection: Connection,
    held: format::Held,
    source: &'a ProjectionStore,
    source_access: &'a format::Access,
    target: ProjectionStore,
    proof: ConversionReceipt,
}
impl Conversion<'_> {
    fn is_accepted(&self) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT ready FROM projection_conversion WHERE singleton=1",
            [],
            |r| r.get(0),
        )?)
    }

    /// The contents the captures of the source keep.
    fn captured(&self) -> Result<Vec<CapturedFile>> {
        let mut q = self.source_access.connection.prepare("SELECT file_id,SUM(length(bytes)) FROM projection_capture_chunks GROUP BY file_id ORDER BY file_id")?;
        q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)))?
            .map(|row| {
                let (id, bytes) = row?;
                Ok(CapturedFile {
                    file_id: FileId::parse(id).map_err(invalid)?,
                    bytes,
                    executable: false,
                })
            })
            .collect()
    }

    /// Reserves the room of the `captured` contents and of the checkout.
    fn reserve(
        &self,
        captured: &[CapturedFile],
        checkout: &BTreeMap<String, Option<CapturedFile>>,
    ) -> Result<String> {
        let checkout = checkout.values().flatten();
        let bytes = checkout.clone().try_fold(0u64, |total, file| {
            total
                .checked_add(file.bytes)
                .ok_or_else(|| invalid("conversion size overflow"))
        })?;
        let files: Vec<_> = captured.iter().chain(checkout).cloned().collect();
        retention::reserve(
            &self.connection,
            &self.target,
            &format!("conversion:{}", shared::digest(&self.proof)?),
            &self.proof.checkout_digest,
            &files,
            bytes,
        )?;
        retention::active_budget(&self.connection)
    }

    fn install_captured(&mut self, file: &CapturedFile, reservation: &str) -> Result<()> {
        let mut spool = crate::private_spool_file()?;
        let c = &self.source_access.connection;
        capture::storage::stream_file(c, self.source, file, &mut spool)?;
        let digest = self.proof.source_database_digest.clone();
        self.install(spool, file, reservation, "import", &digest)
    }

    fn install_checkout(
        &mut self,
        input: &std::fs::File,
        file: &CapturedFile,
        reservation: &str,
    ) -> Result<()> {
        let digest = self.proof.checkout_digest.clone();
        self.install(input, file, reservation, "conversion-checkout", &digest)
    }

    /// Puts a content in the family, and the claim that keeps it there.
    fn install(
        &mut self,
        mut input: impl Read + Seek,
        file: &CapturedFile,
        reservation: &str,
        kind: &str,
        owner: &str,
    ) -> Result<()> {
        let lease = self.held.lease()?;
        input.seek(SeekFrom::Start(0))?;
        let manifest = lease.install_file(&mut input, file, reservation)?;
        let tx = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        retention::accept_claim(&tx, &self.target, lease, kind, owner, &[manifest])?;
        Ok(tx.commit()?)
    }

    /// The source did not change, and the copy is whole.
    fn verify_copy(&self, snapshot: &ProjectionSnapshot) -> Result<()> {
        let (c, target, proof) = (&self.connection, &self.target, &self.proof);
        let identity = proof.destination_identity.clone();
        if receipt(self.source, self.source_access, identity)? != *proof {
            return Err(invalid(
                "conversion source changed; destination remains unready",
            ));
        }
        let copied = capture::scan::scan(target, c, snapshot, false)?.files;
        if shared::digest(&copied)? != proof.checkout_digest {
            return Err(invalid("converted checkout differs from source witness"));
        }
        retention::fsck(c, target)?;
        for sequence in 1..=proof.imported_capture_count {
            capture::storage::load(c, target, sequence)?;
            publication::storage::completed_record(c, target, sequence)?;
        }
        Ok(())
    }

    fn accept(&mut self) -> Result<()> {
        let tx = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Destination-only temporary duplicate bytes; original source is untouched.
        tx.execute("DELETE FROM projection_capture_chunks", [])?;
        tx.execute(
            "UPDATE projection_conversion SET ready=1 WHERE singleton=1",
            [],
        )?;
        retention::finish_budget(&tx, &self.target)?;
        Ok(tx.commit()?)
    }

    /// Makes an accepted conversion a member as any other.
    fn publish(
        self,
        faults: &dyn ConversionFaults,
    ) -> Result<(ProjectionStore, ConversionReceipt)> {
        self.held.lease()?.register(&self.target.marker, true)?;
        faults.check(ConversionPoint::ReadyRegistered)?;
        retention::settle(&self.connection, &self.target)?;
        self.source_access.verify()?;
        let Self {
            connection,
            held,
            target,
            proof,
            ..
        } = self;
        drop(connection);
        drop(held);
        Ok((ProjectionStore::open(&target.root)?, proof))
    }
}

impl PartialStoreFamily {
    /// Abandon only an unready member: a conversion or a creation interrupted at
    /// any point. Its registration names it, since a missing `FORMAT` or checkout
    /// cannot. Physical source, destination checkout and private database
    /// survive; registry/claims cease blocking GC. A ready member, accepted new
    /// local history and an unreadable private identity are never forgotten.
    pub fn abandon_conversion(&self, destination: impl AsRef<Path>) -> Result<()> {
        let root = std::path::absolute(destination)?;
        let lease = self.lease(SessionMode::Exclusive)?;
        let interrupted = lease.initializing_at(&root)?;
        if interrupted.is_empty() {
            return Err(invalid(
                "no interrupted conversion is registered for this destination",
            ));
        }
        interrupted
            .into_iter()
            .try_for_each(|marker| self.abandon(&lease, marker))
    }
    fn abandon(&self, lease: &shared::Lease, marker: format::Marker) -> Result<()> {
        if !self.owns(&marker) || lease.registered_state(&marker)? != "initializing" {
            return Err(invalid("interrupted member does not belong to this family"));
        }
        let target = ProjectionStore {
            root: PathBuf::from(&marker.checkout_root),
            marker,
        };
        let owner = &target.identity().worktree_id;
        let path = target.marker.metadata_path(&target.root);
        let database_path = path.join("projection.sqlite3");
        let _lock = StoreLock::acquire_existing(&path.join("layrs.lock"), SessionMode::Exclusive)
            .map_err(invalid)?;
        let metadata = PinnedDirectory::open(&path)?;
        let pin = super::file::DatabasePin::open(&database_path)?;
        if !target.marker.binds(&metadata, &pin) {
            return Err(invalid(
                "private metadata of the member replaced; restore backup before recovery",
            ));
        }
        pin.verify(&database_path)?;
        // A writer may recover a journal: the identity is read before one opens.
        database::validate(&database::connect(&database_path, false)?, &target.marker)?;
        let mut c = database::connect(&database_path, true)?;
        database::validate(&c, &target.marker)?;
        require_unaccepted(&c, &target)?;
        for reservation in lease.reservations(owner)? {
            lease.cancel_installations(&reservation, owner)?;
        }
        retire_claims(&mut c)?;
        pin.verify(&database_path)?;
        metadata.verify_path_identity()?;
        lease.unregister(owner)
    }
}

/// What the member holds is the copy of its source, or nothing.
fn require_unaccepted(c: &Connection, target: &ProjectionStore) -> Result<()> {
    let imported: bool =
        c.query_row("SELECT EXISTS(SELECT 1 FROM projection_imports)", [], |r| {
            r.get(0)
        })?;
    let copied = if imported {
        provenance(c, target)?
            .ok_or_else(|| invalid("missing import proof"))?
            .imported_capture_count
    } else {
        if database::current(c)?.generation != 0 || c.query_row("SELECT EXISTS(SELECT 1 FROM projection_claims) OR EXISTS(SELECT 1 FROM projection_preparations) OR EXISTS(SELECT 1 FROM projection_budgets) OR EXISTS(SELECT 1 FROM projection_prejournal) OR EXISTS(SELECT 1 FROM projection_publications)",[],|r|r.get::<_,bool>(0))? {
            return Err(invalid("bootstrap contains accepted dependencies; retained"));
        }
        0
    };
    let captures: u64 = c.query_row(
        "SELECT COALESCE(MAX(sequence),0) FROM projection_captures",
        [],
        |r| r.get(0),
    )?;
    if captures > copied {
        return Err(invalid("destination has new local captures; retained"));
    }
    let ready: bool = c.query_row(
        "SELECT COALESCE((SELECT ready FROM projection_conversion WHERE singleton=1),0)",
        [],
        |r| r.get(0),
    )?;
    if ready {
        return Err(invalid("destination acceptance committed; resume instead"));
    }
    database::require_mutable(c)
}

/// Even DELETE on an empty table can advance SQLite's header counters: a member
/// that owns nothing keeps its database byte-for-byte.
fn retire_claims(c: &mut Connection) -> Result<()> {
    let owns: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM projection_claims) OR EXISTS(SELECT 1 FROM projection_budgets)",
        [],
        |r| r.get(0),
    )?;
    if owns {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM projection_claims", [])?;
        tx.execute("DELETE FROM projection_budgets", [])?;
        tx.commit()?;
    }
    Ok(())
}
