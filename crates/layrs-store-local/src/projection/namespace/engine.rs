use super::*;
use crate::secure_fs::PinnedFile;
use layrs_core::scm::FileId;
use std::{collections::BTreeMap, io::Write};

const SCHEMA: &str = "layrs.projection-namespace.v1";
const STAGING: &str = ".layrs/namespace-staging/";
const MAX_JOURNAL: usize = 64 * 1024;
/// A directory move leaves its journal and its history in the same tables.
const MAX_DIRECTORY_JOURNAL: usize = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Journal {
    schema_version: String,
    preview: NamespacePreview,
    source_path: String,
    file: CapturedFile,
    identity: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SchemaTag {
    schema_version: String,
}

pub(super) fn apply(
    store: &ProjectionStore,
    expected: &NamespacePreview,
    create_bytes: Option<&[u8]>,
    faults: &dyn NamespaceFaults,
) -> Result<CapturedPatch> {
    if expected.digest != expected.computed_digest()? {
        return Err(invalid("namespace preview digest mismatch"));
    }
    let access = format::access(store, SessionMode::Exclusive)?;
    access.run(|c, held| {
        database::require_mutable(c)?;
        if let Some(capture) = completed(c, held, expected, create_bytes)? {
            return Ok(capture);
        }
        let state = database::current(c)?;
        let mut actual = preview(c, held, &state, &expected.mutation)?;
        actual.operation_id = expected.operation_id.clone();
        actual.digest = actual.computed_digest()?;
        if &actual != expected {
            return Err(invalid("namespace preview is stale"));
        }
        retention::require_no_staging(c, held)?;
        let operation = format!("namespace:{}", expected.operation_id);
        let file = resulting_file(expected, create_bytes)?;
        require_budget(c, held, &state.snapshot, &expected.mutation, &file)?;
        let destination = expected.mutation.destination().to_string();
        let mut changes = BTreeMap::from([(destination, Some(file.clone()))]);
        if let NamespaceMutation::Move { source, .. } = &expected.mutation {
            changes.insert(source.to_string(), None);
        }
        retention::reserve_checkout(c, held, &operation, &state.snapshot, &changes)?;
        let root = PinnedDirectory::open(&held.store.root)?;
        let source_path = match (&expected.mutation, create_bytes) {
            (NamespaceMutation::Move { source, .. }, _) => source.to_string(),
            (_, bytes) => stage(c, held, &root, &operation, bytes.unwrap_or_default())?,
        };
        let source = root.open_relative_file(Path::new(&source_path))?;
        let journal = Journal {
            schema_version: SCHEMA.into(),
            preview: expected.clone(),
            identity: file::identity(source.file())?,
            source_path,
            file,
        };
        journal.verify(&root, &journal.source_path)?;
        let payload = canonical_json(&journal).map_err(invalid)?;
        if payload.len() > MAX_JOURNAL {
            return Err(invalid("namespace journal exceeds64KiB"));
        }
        held.validate(c)?;
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if held.family.is_some() {
            let (kind, owner) = ("namespace", &expected.operation_id);
            let protected = retention::protected(&tx, held)?;
            retention::retain_pinned(&tx, held, &protected, &source, &journal.file, kind, owner)?;
        }
        journal::create(&tx, journal::NAMESPACE, &payload)?;
        retention::accept_staging(&tx, held, &operation)?;
        tx.commit()?;
        drop(source);
        faults.check(NamespacePoint::JournalDurable)?;
        finish(c, held, &journal, faults)
    })
}

/// The file the mutation leaves at its destination.
fn resulting_file(expected: &NamespacePreview, bytes: Option<&[u8]>) -> Result<CapturedFile> {
    match (&expected.mutation, bytes) {
        (NamespaceMutation::Create { .. }, Some(bytes)) => Ok(CapturedFile {
            file_id: FileId::from_bytes(bytes),
            executable: false,
            bytes: bytes.len() as u64,
        }),
        (NamespaceMutation::Move { .. }, None) => expected
            .source_file
            .clone()
            .ok_or_else(|| invalid("missing move source descriptor")),
        _ => Err(invalid(
            "create needs bytes; move must not carry replacement bytes",
        )),
    }
}

/// The capture that records the mutation is within its limits. This is known
/// before anything durable says that the mutation runs.
fn require_budget(
    c: &rusqlite::Connection,
    held: &format::Held,
    snapshot: &ProjectionSnapshot,
    mutation: &NamespaceMutation,
    file: &CapturedFile,
) -> Result<()> {
    let source = match mutation {
        NamespaceMutation::Move { source, .. } => Some(source),
        NamespaceMutation::Create { .. } => None,
    };
    let scan = capture::scan::scan(c, held, snapshot)?;
    let others = scan
        .changes
        .iter()
        .filter(|change| Some(&change.path) != source);
    let files = others.clone().filter_map(|c| c.replacement.as_ref());
    let bytes = file.bytes + files.map(|f| f.bytes).sum::<u64>();
    // Its destination, and its source if the base has it.
    let mut entries = snapshot.entries.iter();
    let removed = entries.any(|e| Some(&e.path) == source && e.target.is_some());
    let changes = others.count() + 1 + usize::from(removed);
    if bytes > MAX_PATCH_BYTES as u64 || changes > 1024 {
        return Err(invalid("the change would exceed the capture budget"));
    }
    Ok(())
}

/// Writes the bytes of a new file where they wait for their journal. Returns
/// their path in the checkout.
fn stage(
    c: &rusqlite::Connection,
    held: &format::Held,
    root: &PinnedDirectory,
    operation: &str,
    bytes: &[u8],
) -> Result<String> {
    let staging = root
        .open_child(".layrs".as_ref())?
        .ensure_child("namespace-staging".as_ref())?;
    let name = unique_id()?;
    let path = format!("{STAGING}{name}");
    let mut file = staging.create_file(name.as_ref())?;
    retention::track_file(c, held, operation, &path, &file)?;
    file.file_mut().write_all(bytes)?;
    install::files::set_mode(file.file(), false)?;
    file.file().sync_all()?;
    staging.sync()?;
    Ok(path)
}

pub(in crate::projection) fn resume_with_access(access: format::Access) -> Result<CapturedPatch> {
    access.run(|c, held| {
        journal::require_alone(c, journal::NAMESPACE)?;
        let bytes = journal::require(c, journal::NAMESPACE, MAX_DIRECTORY_JOURNAL)?;
        let tag: SchemaTag = serde_json::from_slice(&bytes).map_err(invalid)?;
        if tag.schema_version == directory_move::JOURNAL_SCHEMA {
            return directory_move::resume_payload(c, held, &bytes);
        }
        finish(c, held, &Journal::decode(&bytes)?, &NoNamespaceFaults)
    })
}

impl Journal {
    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_JOURNAL {
            return Err(invalid("namespace journal exceeds64KiB"));
        }
        let journal: Self = serde_json::from_slice(bytes).map_err(invalid)?;
        if canonical_json(&journal).map_err(invalid)? != bytes {
            return Err(invalid("namespace journal is not canonical"));
        }
        Ok(journal)
    }

    /// Its file is at `path`.
    fn verify(&self, root: &PinnedDirectory, path: &str) -> Result<PinnedFile> {
        file::verified(root, path, &self.file, &self.identity)
    }
}

fn finish(
    c: &mut rusqlite::Connection,
    held: &format::Held,
    journal: &Journal,
    faults: &dyn NamespaceFaults,
) -> Result<CapturedPatch> {
    let state = database::current(c)?;
    let expected = &journal.preview;
    validate_journal(&state, journal)?;
    let root = PinnedDirectory::open(&held.store.root)?;
    let destination = expected.mutation.destination().as_str();
    if file::present(&held.store.root.join(&journal.source_path))? {
        let source = journal.verify(&root, &journal.source_path)?;
        install::files::destination_absent(&root, &held.store.root, destination)?;
        let (parent, name) = root.components_to_parent(Path::new(destination))?;
        if source.rename_to(&parent, &name)? {
            return Err(invalid(
                "namespace destination appeared; nothing overwritten",
            ));
        }
        source.sync_parent()?;
        parent.sync()?;
        root.verify_path_identity()?;
    }
    journal.verify(&root, destination)?;
    faults.check(NamespacePoint::PathApplied)?;
    let scan = capture::scan::scan(c, held, &state.snapshot)?;
    journal.verify(&root, destination)?;
    held.validate(c)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let capture = capture::storage::persist_in_transaction(&tx, held, &state, scan)?;
    let bytes = canonical_json(journal).map_err(invalid)?;
    tx.execute(
        "INSERT INTO projection_namespace_operations VALUES(?1,?2,?3)",
        params![expected.digest, capture.sequence, bytes],
    )?;
    journal::remove(&tx, journal::NAMESPACE)?;
    retention::transfer(
        &tx,
        held,
        "namespace",
        &expected.operation_id,
        "namespace-history",
        &capture.digest,
    )?;
    faults.check(NamespacePoint::BeforeCommit)?;
    tx.commit()?;
    faults.check(NamespacePoint::AfterCommit)?;
    Ok(capture)
}

/// The journal does what its preview says, on this very generation.
fn validate_journal(state: &VersionedProjection, journal: &Journal) -> Result<()> {
    let expected = &journal.preview;
    if journal.schema_version != SCHEMA
        || expected.digest != expected.computed_digest()?
        || state.generation != expected.projection_generation
        || state.digest != expected.projection_digest
        || journal.file.bytes > MAX_PATCH_BYTES as u64
    {
        return Err(invalid("namespace recovery identity mismatch"));
    }
    validate_mutation(&state.snapshot, &expected.mutation)?;
    let source_matches = match &expected.mutation {
        NamespaceMutation::Move { source, .. } => {
            source.as_str() == journal.source_path
                && expected.source_file.as_ref() == Some(&journal.file)
        }
        NamespaceMutation::Create { .. } => {
            let name = journal.source_path.strip_prefix(STAGING).unwrap_or("");
            (1..=128).contains(&name.len())
                && name.bytes().all(|b| b.is_ascii_digit() || b == b'-')
                && !journal.file.executable
                && expected.source_file.is_none()
        }
    };
    if !source_matches {
        return Err(invalid("namespace journal source mismatch"));
    }
    Ok(())
}

fn completed(
    c: &rusqlite::Connection,
    held: &format::Held,
    preview: &NamespacePreview,
    bytes: Option<&[u8]>,
) -> Result<Option<CapturedPatch>> {
    let exists: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM projection_namespace_operations WHERE preview_digest=?1)",
        [&preview.digest],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let length: u64 = c.query_row(
        "SELECT length(payload) FROM projection_namespace_operations WHERE preview_digest=?1",
        [&preview.digest],
        |r| r.get(0),
    )?;
    if length > MAX_JOURNAL as u64 {
        return Err(invalid("namespace history document exceeds64KiB"));
    }
    let (sequence,payload):(u64,Vec<u8>)=c.query_row("SELECT capture_sequence,payload FROM projection_namespace_operations WHERE preview_digest=?1",[&preview.digest],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let journal = Journal::decode(&payload)?;
    if journal.preview != *preview {
        return Err(invalid("namespace replay identity changed"));
    }
    if resulting_file(preview, bytes)? != journal.file {
        return Err(invalid("namespace replay bytes differ"));
    }
    Ok(Some(capture::storage::load(c, held, sequence)?))
}

/// Verify immutable namespace history without touching live checkout files.
pub(in crate::projection) fn verify_history(
    c: &rusqlite::Connection,
    held: &format::Held,
) -> Result<u64> {
    let count: u64 = c.query_row(
        "SELECT COUNT(*) FROM projection_namespace_operations",
        [],
        |r| r.get(0),
    )?;
    if count > 100_000 {
        return Err(invalid("namespace history exceeds100000 operations"));
    }
    let mut statement=c.prepare("SELECT preview_digest,capture_sequence,length(payload) FROM projection_namespace_operations ORDER BY preview_digest")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let sequence: u64 = row.get(1)?;
        let length: u64 = row.get(2)?;
        if length > MAX_DIRECTORY_JOURNAL as u64 {
            return Err(invalid("namespace history document exceeds8MiB"));
        }
        let payload: Vec<u8> = c.query_row(
            "SELECT payload FROM projection_namespace_operations WHERE preview_digest=?1",
            [&key],
            |r| r.get(0),
        )?;
        let tag: SchemaTag = serde_json::from_slice(&payload).map_err(invalid)?;
        if tag.schema_version == directory_move::JOURNAL_SCHEMA {
            directory_move::verify_history_record(c, held, &key, sequence, &payload)?;
            continue;
        }
        let journal = Journal::decode(&payload)?;
        if journal.schema_version != SCHEMA
            || journal.preview.computed_digest()? != key
            || journal.preview.digest != key
        {
            return Err(invalid("namespace history canonical identity mismatch"));
        }
        let capture = capture::storage::load(c, held, sequence)?;
        if capture.projection_generation != journal.preview.projection_generation
            || capture.projection_digest != journal.preview.projection_digest
        {
            return Err(invalid("namespace history capture base mismatch"));
        }
        let dest = capture
            .changes
            .iter()
            .find(|change| &change.path == journal.preview.mutation.destination())
            .ok_or_else(|| invalid("namespace capture missing destination"))?;
        if dest.expected.is_some() || dest.replacement.as_ref() != Some(&journal.file) {
            return Err(invalid("namespace capture destination mismatch"));
        }
        if let NamespaceMutation::Move { source, .. } = &journal.preview.mutation {
            // A locally created source has no remote entry to remove. Its
            // explicit writable absence observation remains in the base.
            let base_bytes: Vec<u8> = c.query_row(
                "SELECT payload FROM projection_snapshots WHERE generation=?1",
                [capture.projection_generation],
                |r| r.get(0),
            )?;
            let base: ProjectionSnapshot = serde_json::from_slice(&base_bytes).map_err(invalid)?;
            validate_mutation(&base, &journal.preview.mutation)?;
            let source_entry = base
                .entries
                .iter()
                .find(|entry| &entry.path == source)
                .ok_or_else(|| invalid("namespace history source missing"))?;
            let from = capture.changes.iter().find(|change| &change.path == source);
            let source_matches = if source_entry.state == EntryState::Absent {
                from.is_none()
            } else {
                from.is_some_and(|change| change.expected.is_some() && change.replacement.is_none())
            };
            if !source_matches
                || journal.source_path != source.as_str()
                || journal.preview.source_file.as_ref() != Some(&journal.file)
            {
                return Err(invalid("namespace capture source mismatch"));
            }
        }
    }
    Ok(count)
}
