//! The objects of one `put_ordered` batch: which copies are reused, which go
//! into its pack, which are loose files.
use super::pack::{self, FileIdentity, Recipe};
use super::*;
use layrs_core::scm::FileId;
use std::collections::HashSet;
use std::collections::hash_map::{Entry, HashMap};

/// A File the batch stores as one file record: a single-chunk manifest whose
/// chunk and manifest are both new in the batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlannedFile {
    identity: FileIdentity,
    byte_length: u64,
}

/// Which new chunks become file records and which new manifests they cover.
#[derive(Debug, Default)]
pub(crate) struct FileRecordPlan {
    by_chunk: HashMap<[u8; 32], PlannedFile>,
    /// The Files of these records: a batch keeps one for each.
    files: HashSet<[u8; 32]>,
    covered_manifests: HashSet<[u8; 32]>,
}

impl FileRecordPlan {
    /// Plans a file record for each single-chunk manifest of a recipe file
    /// records carry whose chunk is supplied by the batch, when neither is
    /// already registered in `catalog`. One record per chunk (and so per
    /// File); other manifests of the same File stay explicit.
    pub(crate) fn new<'m>(
        catalog: &RegisteredCatalog,
        manifests: impl IntoIterator<Item = &'m FileManifest>,
        supplied_chunks: &HashSet<ChunkId>,
        whole_files: &HashSet<[u8; 32]>,
    ) -> CasResult<Self> {
        let mut plan = Self::default();
        // Whole manifests first: their chunk can only be a file record.
        let mut manifests: Vec<&FileManifest> = manifests.into_iter().collect();
        manifests.sort_by_key(|manifest| !manifest.chunks_are_whole());
        for manifest in manifests {
            let Some(recipe) = Recipe::of(manifest) else {
                continue;
            };
            let file = manifest.file_id().digest_bytes();
            // A File whose whole chunk the batch supplies keeps its v1 form
            // explicit: its file record is the whole one.
            if !manifest.chunks_are_whole() && whole_files.contains(&file) {
                continue;
            }
            let chunk = &manifest.chunks()[0];
            if !supplied_chunks.contains(chunk.chunk_id()) {
                continue;
            }
            let chunk_object = StoreObjectId::ChunkRaw(chunk.chunk_id().clone());
            let manifest_object = StoreObjectId::FileManifest(manifest.id().clone());
            let chunk_raw = pack::raw_digest(&chunk_object)?;
            if !catalog.placements(&chunk_object)?.is_empty()
                || !catalog.placements(&manifest_object)?.is_empty()
            {
                continue;
            }
            let manifest_raw = pack::raw_digest(&manifest_object)?;
            let planned = plan.add(PlannedFile {
                identity: FileIdentity {
                    file_id: file,
                    chunk_id: chunk_raw,
                    recipe,
                    manifest_id: manifest_raw,
                },
                byte_length: manifest.byte_length(),
            });
            if planned {
                plan.covered_manifests.insert(manifest_raw);
            }
        }
        Ok(plan)
    }

    /// Plans the record of a File, and returns whether it is the batch's one
    /// for this File and this chunk.
    fn add(&mut self, planned: PlannedFile) -> bool {
        let identity = planned.identity;
        match self.by_chunk.entry(identity.chunk_id) {
            Entry::Occupied(known) => *known.get() == planned,
            Entry::Vacant(free) => {
                let first = self.files.insert(identity.file_id);
                if first {
                    free.insert(planned);
                }
                first
            }
        }
    }
}

/// A loose content object a batch installed: SQLite registers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LooseInstall {
    pub(crate) object_id: StoreObjectId,
    pub(crate) byte_length: u64,
    /// For a manifest: its FileId and file length.
    pub(crate) file: Option<(FileId, u64)>,
}

/// What a batch published, for its SQLite registration.
#[derive(Debug, Default)]
pub(crate) struct PackPublication {
    pub(crate) pack: Option<NewPack>,
    pub(crate) loose: Vec<LooseInstall>,
    /// The history clock's move, (from, to), registered with the pack.
    pub(crate) history_clock: Option<(u64, u64)>,
}

/// A history record a batch places in its pack.
#[derive(Debug, Clone)]
pub(crate) struct HistoryPut {
    pub(crate) code: u8,
    pub(crate) key: [u8; 32],
    pub(crate) body: Vec<u8>,
    pub(crate) sequence: u64,
    pub(crate) space: Option<String>,
}

/// State of one `put_ordered` batch.
#[derive(Default)]
pub(super) struct PackBatch {
    plan: FileRecordPlan,
    pack: Option<OpenPack>,
    /// The objects it holds, by kind code and raw id.
    members: HashSet<(u8, [u8; 32])>,
    loose: Vec<LooseInstall>,
    publication: Option<PackPublication>,
    history: Vec<HistoryPut>,
    history_clock: Option<(u64, u64)>,
}

impl NativeCas {
    /// The history records of the next `put_ordered` batch, with the clock
    /// move they take. Called after `plan_file_records`, which starts a new
    /// batch state.
    pub(crate) fn plan_history(
        &self,
        records: Vec<HistoryPut>,
        clock: Option<(u64, u64)>,
    ) -> CasResult<()> {
        self.batch_state(|batch| {
            batch.history = records;
            batch.history_clock = clock;
            Ok(())
        })
    }

    /// Plans the file records of the next `put_ordered` batch.
    pub(crate) fn plan_file_records(&self, plan: FileRecordPlan) -> CasResult<()> {
        *lock(&self.pack_batch, &self.root)? = Some(PackBatch {
            plan,
            ..PackBatch::default()
        });
        Ok(())
    }

    /// What the last `put_ordered` batch published.
    pub(crate) fn take_publication(&self) -> CasResult<PackPublication> {
        Ok(lock(&self.pack_batch, &self.root)?
            .take()
            .and_then(|mut batch| batch.publication.take())
            .unwrap_or_default())
    }

    /// One `put_ordered` item. A registered copy that verifies byte for byte
    /// is reused (registered packs were durable before their registration
    /// committed); an object too large for a pack is a loose file; anything
    /// else goes into the batch's pack.
    pub(super) fn put_in_batch(&self, object: &CanonicalObject) -> CasResult<InstallOutcome> {
        let object_id = object.object_id();
        let bytes = encode_object(object)?;
        let packable = bytes.len() <= pack::max_record_body(pack::kind_code(object_id.kind()));
        let binary = if packable {
            binary_record(object, &object_id, &bytes)?
        } else {
            None
        };
        let body = binary.as_deref().unwrap_or(&bytes);
        let existed = if self.has_registered_copy(&object_id, body, &bytes)? {
            crate::perf::count("cas.reused", 1);
            true
        } else if packable {
            validate_new_object(object, &object_id, &bytes)?;
            !self.put_in_pack(object, &object_id, body)?
        } else {
            self.put_loose(object, object_id.clone(), bytes)?;
            // New to SQLite even when its file already existed (an orphan of a
            // failed batch, verified).
            false
        };
        Ok(InstallOutcome { object_id, existed })
    }

    /// Adds a validated object to the batch's pack, `body` being its form
    /// there; `false` when the batch holds it already.
    fn put_in_pack(
        &self,
        object: &CanonicalObject,
        object_id: &StoreObjectId,
        body: &[u8],
    ) -> CasResult<bool> {
        let raw = pack::raw_digest(object_id)?;
        let member = (pack::kind_code(object_id.kind()), raw);
        let form = self.packed_form(object, raw)?;
        if matches!(form, PackedForm::Covered) {
            return self.batch_state(|batch| Ok(batch.members.insert(member)));
        }
        // A large record is compressed before taking the batch lock, so
        // workers compress in parallel.
        let encoded = if pack::is_large(body.len()) {
            let _span = crate::perf::span("cas.encode_large");
            Some(self.encode_block(body)?)
        } else {
            None
        };
        let (new, full) = self.batch_state(|batch| {
            if !batch.members.insert(member) {
                return Ok((false, Vec::new()));
            }
            let open = self.batch_pack(batch)?;
            open.write(|builder, output| match (form, object) {
                (PackedForm::File(identity), _) => {
                    builder.add_file(output, identity, body, encoded)
                }
                (_, CanonicalObject::FileManifest(manifest)) => {
                    builder.add_manifest(output, manifest, body, encoded)
                }
                _ => builder.add_record(output, object_id.kind(), raw, body, encoded),
            })?;
            self.spill_if_over(&mut open.output)?;
            Ok((true, open.builder.take_handed()))
        })?;
        // Compressed outside the lock every worker shares.
        for (index, block) in full {
            let encoded = self.encode_block(&block)?;
            self.batch_state(|batch| {
                let open = self.batch_pack(batch)?;
                open.write(|builder, output| builder.append_encoded(output, index, encoded))?;
                self.spill_if_over(&mut open.output)
            })?;
        }
        Ok(new)
    }

    fn encode_block(&self, raw: &[u8]) -> CasResult<pack::EncodedBlock> {
        pack::EncodedBlock::encode(raw)
            .map_err(|error| io_error("compress CAS pack block", &self.staging_dir, error))
    }

    /// The batch's pack, opened by its first record.
    fn batch_pack<'b>(&self, batch: &'b mut PackBatch) -> CasResult<&'b mut OpenPack> {
        match &mut batch.pack {
            Some(open) => Ok(open),
            none => {
                let mut open = self.open_new_pack(self.inline_pack_limit())?;
                open.builder.hand_out_blocks(true);
                Ok(none.insert(open))
            }
        }
    }

    /// How the batch's pack holds `object`, whose raw id is `raw`.
    fn packed_form(&self, object: &CanonicalObject, raw: [u8; 32]) -> CasResult<PackedForm> {
        match object {
            CanonicalObject::ChunkRaw(chunk) => {
                let planned =
                    self.batch_state(|batch| Ok(batch.plan.by_chunk.get(&raw).copied()))?;
                match planned {
                    Some(planned) if planned.byte_length != chunk.byte_length() => Err(corruption(
                        &object.object_id(),
                        "file record plan differs from its chunk",
                    )),
                    Some(planned) => Ok(PackedForm::File(planned.identity)),
                    None if chunk.is_whole() => self.plan_whole_file(chunk).map(PackedForm::File),
                    None => Ok(PackedForm::Explicit),
                }
            }
            CanonicalObject::FileManifest(_) => self.batch_state(|batch| {
                Ok(if batch.plan.covered_manifests.contains(&raw) {
                    PackedForm::Covered
                } else {
                    PackedForm::Explicit
                })
            }),
            _ => Ok(PackedForm::Explicit),
        }
    }

    /// Plans the file record of a whole chunk that has none planned: its
    /// manifest is not in the batch, or a registered copy proved damaged. The
    /// record stands for the manifest too. One record per FileId in a batch.
    fn plan_whole_file(&self, chunk: &Chunk) -> CasResult<FileIdentity> {
        let raw = chunk.id().digest_bytes();
        let failed =
            |reason: String| corruption(&StoreObjectId::ChunkRaw(chunk.id().clone()), reason);
        let manifest = FileManifest::whole(FileId::from_digest_bytes(&raw), chunk.byte_length())
            .map_err(|error| failed(error.to_string()))?;
        let identity = FileIdentity {
            file_id: raw,
            chunk_id: raw,
            recipe: Recipe::Whole,
            manifest_id: manifest.id().digest_bytes(),
        };
        let planned = PlannedFile {
            identity,
            byte_length: chunk.byte_length(),
        };
        if !self.batch_state(|batch| Ok(batch.plan.add(planned)))? {
            return Err(failed(
                "a batch keeps one file record per FileId".to_owned(),
            ));
        }
        Ok(identity)
    }

    /// Whether some registered copy of `object_id` is this object: `body`
    /// is its form in a pack, `canonical` its canonical bytes. A damaged
    /// registered copy never blocks a write: a sound copy is written again
    /// (reads try every copy).
    fn has_registered_copy(
        &self,
        object_id: &StoreObjectId,
        body: &[u8],
        canonical: &[u8],
    ) -> CasResult<bool> {
        let catalog = self.catalog()?;
        let mut mismatch = false;
        for placement in catalog.placements(object_id)? {
            // Stored byte for byte as this object's form (whose canonical
            // bytes hash to its id): no decoding needed.
            if let Ok(Some(stored)) = catalog.placement_body(self, placement) {
                if stored == body {
                    return Ok(true);
                }
            }
            if let Ok(existing) = catalog.read_placement(self, object_id, placement) {
                if encode_object(&existing)? == canonical {
                    return Ok(true);
                }
                mismatch = true;
            }
        }
        if mismatch {
            return Err(CasError::ExistingObjectMismatch {
                kind: object_id.kind(),
                id: object_id.to_string(),
            });
        }
        Ok(false)
    }

    /// Installs an object too large for a pack as a loose file, for the
    /// batch to register.
    fn put_loose(
        &self,
        object: &CanonicalObject,
        object_id: StoreObjectId,
        bytes: Vec<u8>,
    ) -> CasResult<()> {
        let file = match object {
            CanonicalObject::FileManifest(manifest) => {
                Some((manifest.file_id().clone(), manifest.byte_length()))
            }
            _ => None,
        };
        let install = LooseInstall {
            object_id: object_id.clone(),
            byte_length: bytes.len() as u64,
            file,
        };
        self.install_loose(object_id, bytes)?;
        self.batch_state(|batch| {
            batch.loose.push(install);
            Ok(())
        })
    }

    fn batch_state<T>(&self, f: impl FnOnce(&mut PackBatch) -> CasResult<T>) -> CasResult<T> {
        let mut batch = lock(&self.pack_batch, &self.root)?;
        f(batch.get_or_insert_with(PackBatch::default))
    }

    /// Seals and publishes the batch's pack (when it holds anything), after
    /// every worker finished cleanly and before the batch's durability step,
    /// and records what SQLite must register.
    pub(super) fn finish_pack_batch(&self) -> CasResult<()> {
        self.batch_state(|batch| {
            let history = std::mem::take(&mut batch.history);
            if !history.is_empty() {
                self.batch_pack(batch)?;
            }
            let pack = match batch.pack.take() {
                Some(open) => Some(self.finish_batch_pack(open, history)?),
                None => None,
            };
            batch.publication = Some(PackPublication {
                pack,
                loose: std::mem::take(&mut batch.loose),
                history_clock: batch.history_clock.take(),
            });
            Ok(())
        })
    }

    /// Adds the history records after the content records, in plan order
    /// (Operations, then StepObservations): copies keep this order, which
    /// places a batch's history next to its Steps and Views.
    fn finish_batch_pack(
        &self,
        mut open: OpenPack,
        history: Vec<HistoryPut>,
    ) -> CasResult<NewPack> {
        // No worker is left to encode its blocks.
        open.builder.hand_out_blocks(false);
        for record in history {
            open.write(|builder, output| {
                builder.add_history_record(
                    output,
                    record.code,
                    record.key,
                    &record.body,
                    record.sequence,
                    record.space,
                )
            })?;
        }
        self.publish_pack(open)
    }

    /// Abandons what the batch wrote and has not published (its staging file is
    /// removed).
    pub(super) fn abandon_pack_batch(&self) {
        if let Ok(mut batch) = self.pack_batch.lock() {
            if let Some(batch) = batch.as_mut() {
                *batch = PackBatch {
                    publication: batch.publication.take(),
                    ..PackBatch::default()
                };
            }
        }
    }
}

/// How a batch's pack holds an object.
enum PackedForm {
    /// The record of a File of one chunk: this chunk.
    File(FileIdentity),
    /// A manifest that the record of its File stands for.
    Covered,
    /// A record of its own.
    Explicit,
}

/// Checks that `bytes` are the canonical form of the object `object_id` names.
/// A whole file's chunk is named in the domain of files.
fn validate_new_object(
    object: &CanonicalObject,
    object_id: &StoreObjectId,
    bytes: &[u8],
) -> CasResult<()> {
    match object {
        CanonicalObject::ChunkRaw(chunk) if chunk.is_whole() => {
            validate_file_record_chunk(chunk.id().clone(), bytes, Recipe::Whole).map(|_| ())
        }
        _ => validate_stored_bytes(object_id, bytes).map(|_| ()),
    }
}

/// The binary form of a Tree, Step or View whose canonical bytes are `bytes`,
/// proven to decode back to them; none for the kinds kept as they are.
fn binary_record(
    object: &CanonicalObject,
    object_id: &StoreObjectId,
    bytes: &[u8],
) -> CasResult<Option<Vec<u8>>> {
    match object {
        CanonicalObject::Tree(tree) => {
            let binary = encode_tree_binary(tree);
            decode_tree_binary(object_id, &binary)?;
            Ok(Some(binary))
        }
        CanonicalObject::Step(_) | CanonicalObject::RepositoryView(_) => {
            let own = object_id.to_string();
            let binary = encode_value_binary(bytes, Some(&own))
                .ok_or_else(|| corruption(object_id, "record is not JSON"))?;
            let limit = pack::max_record_body(pack::kind_code(object_id.kind())) as u64;
            if decode_value_binary(&binary, Some(&own), limit).as_deref() != Some(bytes) {
                return Err(corruption(object_id, "binary record does not decode back"));
            }
            Ok(Some(binary))
        }
        _ => Ok(None),
    }
}
