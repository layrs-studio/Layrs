//! What these tests build Stores from, and how they look into them.
use super::*;

pub const MIB: usize = 1024 * 1024;

/// A new Store of which every pack is a file: these tests damage and count
/// them. Tests of inline packs set the limit back.
pub fn create(root: &Path, label: &str) {
    set_inline_pack_limit(root, Some(0));
    init(root, StoreId::parse(format!("store:{label}")).unwrap()).unwrap();
}

pub fn timestamp() -> Timestamp {
    Timestamp::parse("2026-11-06T00:00:00Z").unwrap()
}

#[derive(Clone, Copy)]
pub enum Recipe {
    Fixed,
    Single,
    Half,
    /// One chunk named by the FileId.
    Whole,
}

/// One File: its chunks (by its recipe) and manifest.
#[derive(Clone)]
pub struct File {
    pub name: String,
    pub chunks: Vec<Chunk>,
    pub manifest: FileManifest,
}

pub fn file(name: &str, bytes: &[u8], recipe: Recipe) -> File {
    if let Recipe::Whole = recipe {
        let chunks = vec![Chunk::whole(bytes.to_vec()).unwrap()];
        let manifest = FileManifest::from_chunks(ChunkingDescriptor::whole(), &chunks).unwrap();
        return File {
            name: name.into(),
            chunks,
            manifest,
        };
    }
    let (chunking, size) = match recipe {
        Recipe::Whole => unreachable!("handled above"),
        Recipe::Fixed => (fixed_chunking(bytes.len() as u64), MIB),
        Recipe::Single => (ChunkingDescriptor::single(), usize::MAX),
        Recipe::Half => (
            ChunkingDescriptor::deterministic_fixed(512 * 1024).unwrap(),
            512 * 1024,
        ),
    };
    let chunks: Vec<Chunk> = bytes
        .chunks(size.min(bytes.len().max(1)))
        .filter(|part| !part.is_empty())
        .map(|part| Chunk::new(part.to_vec()).unwrap())
        .collect();
    let manifest = FileManifest::from_chunks(chunking, &chunks).unwrap();
    File {
        name: name.into(),
        chunks,
        manifest,
    }
}

/// The `n`th of the small Files a test adds.
pub fn numbered(n: usize) -> File {
    let content = format!("content {n}");
    file(&format!("f{n}.txt"), content.as_bytes(), Recipe::Fixed)
}

pub fn file_objects(files: &[File]) -> Vec<CanonicalObject> {
    let mut objects = Vec::new();
    for file in files {
        objects.extend(file.chunks.iter().cloned().map(CanonicalObject::ChunkRaw));
        objects.push(CanonicalObject::FileManifest(file.manifest.clone()));
    }
    objects
}

pub fn tree_of(files: &[File]) -> Tree {
    let mut entries: Vec<TreeEntry> = files
        .iter()
        .map(|file| {
            TreeEntry::new(
                RepoPathComponent::parse(&file.name).unwrap(),
                TreeEntryTarget::file(file.manifest.file_id().clone()),
                false,
            )
        })
        .collect();
    entries.sort_by(|left, right| left.name().as_str().cmp(right.name().as_str()));
    Tree::new(entries).unwrap()
}

/// A Space and its current head, to chain capture batches.
pub struct Lane {
    pub space: Space,
    pub layer: Layer,
    pub head: OperationId,
    pub view: RepositoryViewId,
    pub generation: u64,
    pub sequence: u64,
}

pub fn dedup(objects: Vec<CanonicalObject>) -> Vec<CanonicalObject> {
    let mut seen = BTreeSet::new();
    objects
        .into_iter()
        .filter(|object| seen.insert(object.object_id()))
        .collect()
}

impl Lane {
    /// The Initialize batch of a new Space holding `files` in one Step.
    pub fn begin(label: &str, files: &[File]) -> (Self, WriteBatch) {
        let space = Space::new(
            SpaceId::parse(format!("space:{label}")).unwrap(),
            "Space",
            timestamp(),
            Metadata::empty(),
        )
        .unwrap();
        let layer = Layer::new(
            LayerId::parse(format!("layer:{label}")).unwrap(),
            space.id().clone(),
            "Main",
            LayerKind::Base,
            LayerStatus::Active,
            vec![],
            LayerSettings::new(true, 100).unwrap(),
            timestamp(),
            Metadata::empty(),
        )
        .unwrap();
        let tree = tree_of(files);
        let step = Step::new(vec![], tree.id().clone()).unwrap();
        let view = RepositoryView::new(
            space.id().clone(),
            vec![LayerHeadSet::new(layer.id().clone(), vec![step.id().clone()]).unwrap()],
            vec![],
            vec![],
            vec![],
        )
        .unwrap();
        let operation = Operation::new(
            OperationId::parse(format!("operation:{label}-0")).unwrap(),
            space.id().clone(),
            vec![],
            view.id().clone(),
            OperationKind::Initialize,
            "Initialize",
            vec![],
            None,
            None,
            timestamp(),
            Metadata::empty(),
        )
        .unwrap();
        let mut objects = file_objects(files);
        objects.extend([
            CanonicalObject::Tree(tree),
            CanonicalObject::Step(step),
            CanonicalObject::RepositoryView(view.clone()),
        ]);
        let objects = dedup(objects);
        let admissions = objects
            .iter()
            .map(|object| SpaceObjectAdmission::new(space.id().clone(), object.object_id()))
            .collect();
        let batch = WriteBatch::new(
            TransactionId::new(format!("transaction:{label}-0")).unwrap(),
            objects,
            vec![
                EntityRecord::Space(space.clone()),
                EntityRecord::Layer(layer.clone()),
                EntityRecord::Operation(operation.clone()),
            ],
            admissions,
            vec![
                StoreMutation::RepositoryView(
                    RepositoryViewCas::new(space.id().clone(), 0, None, view.id().clone()).unwrap(),
                ),
                StoreMutation::OperationHeads(
                    OperationHeadsCas::new(
                        space.id().clone(),
                        vec![],
                        operation.id().clone(),
                        vec![operation.id().clone()],
                    )
                    .unwrap(),
                ),
            ],
        )
        .unwrap();
        (
            Self {
                space,
                layer,
                head: operation.id().clone(),
                view: view.id().clone(),
                generation: 1,
                sequence: 0,
            },
            batch,
        )
    }

    /// A capture of `files` and `added`, which it carries.
    pub fn add(&mut self, files: &mut Vec<File>, added: File) -> WriteBatch {
        let carried = file_objects(std::slice::from_ref(&added));
        files.push(added);
        self.capture(files, carried)
    }

    /// A capture of `files` and one more small File.
    pub fn next(&mut self, files: &mut Vec<File>) -> WriteBatch {
        let added = numbered(files.len());
        self.add(files, added)
    }

    /// A capture whose Step holds `files`; `carried` objects are in the
    /// batch (the others must be durably admitted already).
    pub fn capture(&mut self, files: &[File], carried: Vec<CanonicalObject>) -> WriteBatch {
        self.capture_on(files, carried, vec![])
    }

    /// `capture`, its Step on `parents`.
    pub fn capture_on(
        &mut self,
        files: &[File],
        carried: Vec<CanonicalObject>,
        parents: Vec<StepId>,
    ) -> WriteBatch {
        self.sequence += 1;
        let label = self
            .space
            .id()
            .as_str()
            .trim_start_matches("space:")
            .to_owned();
        let tree = tree_of(files);
        let step = Step::new(parents, tree.id().clone()).unwrap();
        let view = RepositoryView::new(
            self.space.id().clone(),
            vec![LayerHeadSet::new(self.layer.id().clone(), vec![step.id().clone()]).unwrap()],
            vec![],
            vec![],
            vec![],
        )
        .unwrap();
        let operation = Operation::new(
            OperationId::parse(format!("operation:{label}-{}", self.sequence)).unwrap(),
            self.space.id().clone(),
            vec![self.head.clone()],
            view.id().clone(),
            OperationKind::CaptureWorktree,
            "Capture",
            vec![],
            None,
            None,
            timestamp(),
            Metadata::empty(),
        )
        .unwrap();
        let mut objects = carried;
        objects.extend([
            CanonicalObject::Tree(tree),
            CanonicalObject::Step(step),
            CanonicalObject::RepositoryView(view.clone()),
        ]);
        let objects = dedup(objects);
        let admissions = objects
            .iter()
            .map(|object| SpaceObjectAdmission::new(self.space.id().clone(), object.object_id()))
            .collect();
        let batch = WriteBatch::new(
            TransactionId::new(format!("transaction:{label}-{}", self.sequence)).unwrap(),
            objects,
            vec![EntityRecord::Operation(operation.clone())],
            admissions,
            vec![
                StoreMutation::RepositoryView(
                    RepositoryViewCas::new(
                        self.space.id().clone(),
                        self.generation,
                        Some(self.view.clone()),
                        view.id().clone(),
                    )
                    .unwrap(),
                ),
                StoreMutation::OperationHeads(
                    OperationHeadsCas::new(
                        self.space.id().clone(),
                        vec![self.head.clone()],
                        operation.id().clone(),
                        vec![operation.id().clone()],
                    )
                    .unwrap(),
                ),
            ],
        )
        .unwrap();
        self.head = operation.id().clone();
        self.view = view.id().clone();
        self.generation += 1;
        batch
    }
}

pub fn sql(root: &Path) -> Connection {
    Connection::open(root.join("metadata/layrs.sqlite3")).unwrap()
}

pub fn count(root: &Path, query: &str) -> i64 {
    sql(root).query_row(query, [], |row| row.get(0)).unwrap()
}

pub fn packs(root: &Path) -> Vec<PathBuf> {
    let mut packs: Vec<PathBuf> = fs::read_dir(root.join("objects/packs"))
        .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
        .unwrap_or_default();
    packs.sort();
    packs
}

pub fn registered_packs(root: &Path) -> Vec<String> {
    let connection = sql(root);
    let mut statement = connection
        .prepare("SELECT name FROM cas_packs ORDER BY pack_seq")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// `files`, all the Store holds with their FileIds, are read back exactly
/// and admitted to `space`.
pub fn assert_answers(root: &Path, files: &[File], space: &SpaceId) {
    let store = open(root).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    for file in files {
        let id = file.manifest.file_id();
        let same: Vec<&File> = files
            .iter()
            .filter(|other| other.manifest.file_id() == id)
            .collect();
        let manifests: BTreeSet<_> = same.iter().map(|file| file.manifest.id().clone()).collect();
        let chunks: BTreeSet<_> = same
            .iter()
            .flat_map(|file| &file.chunks)
            .map(|chunk| chunk.id().clone())
            .collect();
        assert_eq!(
            reader.file_length_metadata(id).unwrap(),
            Some(file.manifest.byte_length()),
            "{}",
            file.name
        );
        assert!(reader.file_present_metadata(id).unwrap());
        let stored = reader.file_manifest_ids_metadata(id).unwrap();
        assert_eq!(stored, manifests.iter().cloned().collect::<Vec<_>>());
        let admitted = NativeScmReader::admitted_manifests_metadata(&reader, [id], space).unwrap();
        assert!(manifests.contains(&admitted[id]), "{}", file.name);
        let held = reader.space_content(space).unwrap();
        assert!(held.has_file(id).unwrap(), "{}", file.name);
        assert!(chunks.iter().all(|chunk| held.has_chunk(chunk).unwrap()));
        let FileAvailability::Present(present) = reader.file_availability(id).unwrap() else {
            panic!("{} is absent", file.name);
        };
        assert_eq!(present.verified_manifest_ids(), stored);
        assert_eq!(
            reader
                .get_file_manifest(file.manifest.id())
                .unwrap()
                .as_ref(),
            Some(&file.manifest)
        );
        let manifest = StoreObjectId::FileManifest(file.manifest.id().clone());
        assert!(reader.object_admitted_metadata(&manifest, space).unwrap());
        for chunk in &file.chunks {
            assert_eq!(reader.get_chunk(chunk.id()).unwrap().as_ref(), Some(chunk));
            assert!(reader.chunk_present_metadata(chunk.id()).unwrap());
            let object = StoreObjectId::ChunkRaw(chunk.id().clone());
            assert!(reader.object_admitted_metadata(&object, space).unwrap());
            assert!(reader.object_admitted_to_space(&object, space).unwrap());
        }
    }
}

pub fn many(count: usize, recipe: Recipe) -> Vec<File> {
    (0..count)
        .map(|i| {
            file(
                &format!("f{i}.txt"),
                format!("line {i}\n{}", "\n".repeat(i % 40)).as_bytes(),
                recipe,
            )
        })
        .collect()
}

/// A batch carrying `objects`, admitted to `space`.
pub fn admitting(label: &str, space: &SpaceId, objects: Vec<CanonicalObject>) -> WriteBatch {
    let admissions = objects
        .iter()
        .map(|object| SpaceObjectAdmission::new(space.clone(), object.object_id()))
        .collect();
    only_objects(label, objects, admissions)
}

/// A batch carrying `objects`, admitted nowhere.
pub fn carrying(label: &str, objects: Vec<CanonicalObject>) -> WriteBatch {
    only_objects(label, objects, vec![])
}

fn only_objects(
    label: &str,
    objects: Vec<CanonicalObject>,
    admissions: Vec<SpaceObjectAdmission>,
) -> WriteBatch {
    WriteBatch::new(
        TransactionId::new(format!("transaction:{label}")).unwrap(),
        objects,
        vec![],
        admissions,
        vec![],
    )
    .unwrap()
}

/// The Files the bitmaps prove closed are exactly those the exact path gives an
/// admitted manifest.
pub fn assert_closure_matches(root: &Path, files: &[File], space: &SpaceId) {
    let store = open(root).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let ids: Vec<&FileId> = files.iter().map(|file| file.manifest.file_id()).collect();
    let closed = reader
        .files_durably_closed_metadata(ids.iter().copied(), space)
        .unwrap();
    let exact: BTreeSet<FileId> =
        NativeScmReader::admitted_manifests_metadata(&reader, ids.iter().copied(), space)
            .unwrap()
            .into_keys()
            .collect();
    assert_eq!(closed, exact, "{space}");
}

pub fn flip(path: &Path, at: u64) {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    file.seek(SeekFrom::Start(at)).unwrap();
    let mut byte = [0_u8; 1];
    file.read_exact(&mut byte).unwrap();
    file.seek(SeekFrom::Start(at)).unwrap();
    file.write_all(&[byte[0] ^ 0x5a]).unwrap();
}

/// The pack and offset of `object`'s first registered copy.
pub fn located(root: &Path, object: &StoreObjectId) -> (PathBuf, u64) {
    let store = open(root).unwrap();
    let location = NativeCas::open(&store)
        .unwrap()
        .locate(object)
        .unwrap()
        .unwrap();
    drop(store);
    let CasLocation::Packed { pack, offset, .. } = location else {
        panic!("{object} is not packed");
    };
    (pack, offset)
}

pub fn flip_located(root: &Path, object: &StoreObjectId) -> PathBuf {
    let (pack, offset) = located(root, object);
    flip(&pack, offset);
    pack
}

/// `batch` with `objects` too, admitted to `space`.
pub fn carrying_too(
    batch: &WriteBatch,
    space: &SpaceId,
    objects: Vec<CanonicalObject>,
) -> WriteBatch {
    let mut admissions = batch.admissions().to_vec();
    let too = objects.iter().map(CanonicalObject::object_id);
    admissions.extend(too.map(|id| SpaceObjectAdmission::new(space.clone(), id)));
    WriteBatch::new(
        batch.transaction_id().clone(),
        dedup([batch.canonical_objects(), &objects].concat()),
        batch.entity_records().to_vec(),
        admissions,
        batch.mutations().to_vec(),
    )
    .unwrap()
}

/// `batch` with `record` too.
pub fn recording_too(batch: &WriteBatch, record: EntityRecord) -> WriteBatch {
    WriteBatch::new(
        batch.transaction_id().clone(),
        batch.canonical_objects().to_vec(),
        [batch.entity_records(), &[record]].concat(),
        batch.admissions().to_vec(),
        batch.mutations().to_vec(),
    )
    .unwrap()
}

/// The content of `batch` under another transaction id.
pub fn under(batch: &WriteBatch, id: &str) -> WriteBatch {
    WriteBatch::new(
        TransactionId::new(id).unwrap(),
        batch.canonical_objects().to_vec(),
        batch.entity_records().to_vec(),
        batch.admissions().to_vec(),
        batch.mutations().to_vec(),
    )
    .unwrap()
}

/// Applies `batch` in a session of its own.
pub fn apply(root: &Path, batch: &WriteBatch) {
    NativeScmRepository::new(root).apply_batch(batch).unwrap();
}

/// The Step `batch` carries.
pub fn step_of(batch: &WriteBatch) -> StepId {
    let steps = batch.canonical_objects().iter();
    let mut steps = steps.filter_map(|object| match object {
        CanonicalObject::Step(step) => Some(step.id().clone()),
        _ => None,
    });
    steps.next().unwrap()
}

/// The Operation `batch` carries.
pub fn operation_of(batch: &WriteBatch) -> Operation {
    let records = batch.entity_records().iter();
    let mut operations = records.filter_map(|record| match record {
        EntityRecord::Operation(operation) => Some(operation.clone()),
        _ => None,
    });
    operations.next().unwrap()
}

/// An observation of `step` in `space`, under `operation`.
pub fn observation(
    id: &str,
    step: &StepId,
    space: &SpaceId,
    operation: Option<&OperationId>,
) -> EntityRecord {
    EntityRecord::StepObservation(StepObservation::new(
        ObservationId::parse(id).unwrap(),
        step.clone(),
        Some(space.clone()),
        operation.cloned(),
        None,
        None,
        None,
        timestamp(),
        CaptureReason::Received,
        Metadata::empty(),
    ))
}

/// The index key of a history record: derived from its kind and its id, 16
/// bytes, then zeros.
pub fn history_key(kind: u8, id: &str) -> [u8; 32] {
    let named = [&[kind][..], id.as_bytes()].concat();
    let mut key = blake3::derive_key("layrs history key v1", &named);
    key[16..].fill(0);
    key
}

/// Removes the file of the `index`th registered pack.
pub fn lose_pack(root: &Path, index: usize) {
    let lost = registered_packs(root).remove(index);
    fs::remove_file(root.join("objects/packs").join(lost)).unwrap();
    forget_loaded_packs();
}

/// fsck reports one damaged or lost pack, and nothing it cannot know beside it.
pub fn assert_only_one_damage(root: &Path) {
    let report = fsck_existing(root, FsckOptions::default()).unwrap();
    let codes: Vec<_> = report.findings.iter().map(|finding| finding.code).collect();
    assert_eq!(
        codes,
        [FsckFindingCode::CasCorruption],
        "{:#?}",
        report.findings
    );
}

/// Incompressible bytes (a fixed linear congruential sequence).
pub fn noise(length: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    (0..length)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect()
}
