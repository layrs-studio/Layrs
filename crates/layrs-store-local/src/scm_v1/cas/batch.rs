//! The objects of one `put_ordered` batch: which copies are reused, which go
//! into its pack, which are loose files.
use super::pack::{self, FILE_KIND, FileIdentity, Recipe};
use super::*;
use layrs_core::scm::FileId;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;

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
        // Whole manifests first: their chunk can only be a file record, and a
        // batch keeps one record per FileId.
        let mut manifests: Vec<&FileManifest> = manifests.into_iter().collect();
        manifests.sort_by_key(|manifest| !manifest.chunks_are_whole());
        let mut planned_files: HashSet<[u8; 32]> = HashSet::new();
        for manifest in manifests {
            let Some(recipe) = Recipe::of(manifest) else {
                continue;
            };
            let file = manifest.file_id().digest_bytes();
            // A File whose whole chunk the batch supplies keeps its v1 form
            // explicit: its file record is the whole one.
            if planned_files.contains(&file)
                || (!manifest.chunks_are_whole() && whole_files.contains(&file))
            {
                continue;
            }
            let chunk = &manifest.chunks()[0];
            if !supplied_chunks.contains(chunk.chunk_id()) {
                continue;
            }
            let chunk_object = StoreObjectId::ChunkRaw(chunk.chunk_id().clone());
            let manifest_object = StoreObjectId::FileManifest(manifest.id().clone());
            let chunk_raw = pack::raw_digest(&chunk_object)?;
            if plan.by_chunk.contains_key(&chunk_raw)
                || !catalog.placements(&chunk_object)?.is_empty()
                || !catalog.placements(&manifest_object)?.is_empty()
            {
                continue;
            }
            let manifest_raw = pack::raw_digest(&manifest_object)?;
            planned_files.insert(file);
            plan.covered_manifests.insert(manifest_raw);
            plan.by_chunk.insert(
                chunk_raw,
                PlannedFile {
                    identity: FileIdentity {
                        file_id: file,
                        chunk_id: chunk_raw,
                        recipe,
                        manifest_id: manifest_raw,
                    },
                    byte_length: manifest.byte_length(),
                },
            );
        }
        Ok(plan)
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
    /// The batch's pack: name, metadata digest, logical entries.
    pub(crate) pack: Option<(OsString, [u8; 32], u64)>,
    /// Its image when it is registered inline.
    pub(crate) inline: Option<Vec<u8>>,
    /// Its sizes, as the consolidation budgets count them.
    pub(crate) stats: Option<PackStats>,
    /// Its keys row.
    pub(crate) keys: Option<super::keys::PackKeys>,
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
    members: HashSet<(u8, [u8; 32])>,
    files: HashSet<[u8; 32]>,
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
        let mut batch = self
            .pack_batch
            .lock()
            .map_err(|_| io_error("lock CAS batch", &self.root, io::Error::other("poisoned")))?;
        *batch = Some(PackBatch {
            plan,
            ..PackBatch::default()
        });
        Ok(())
    }

    /// What the last `put_ordered` batch published.
    pub(crate) fn take_publication(&self) -> CasResult<PackPublication> {
        Ok(self
            .pack_batch
            .lock()
            .map_err(|_| io_error("lock CAS batch", &self.root, io::Error::other("poisoned")))?
            .take()
            .and_then(|mut batch| batch.publication.take())
            .unwrap_or_default())
    }

    /// One `put_ordered` item. A registered copy that verifies byte for byte
    /// is reused (registered packs were durable before their registration
    /// committed); an object too large for a pack is a loose file; anything
    /// else goes into the batch's pack.
    pub(super) fn put_in_batch(&self, object: &CanonicalObject) -> CasResult<Slot> {
        let object_id = object.object_id();
        let bytes = encode_object(object)?;
        let bytes_len = bytes.len() as u64;
        let code = pack::kind_code(object_id.kind());
        let packable = bytes.len() <= pack::max_record_body(code);
        let binary = if packable {
            binary_record(object, &object_id, &bytes)?
        } else {
            None
        };
        let body = binary.as_deref().unwrap_or(&bytes);
        if self.has_registered_copy(&object_id, body, &bytes)? {
            crate::perf::count("cas.reused", 1);
            return Ok(Slot::Done(InstallOutcome {
                path: self.object_path(&object_id)?,
                object_id,
                existed: true,
                bytes_len,
            }));
        }
        if !packable {
            return self.put_loose(object, object_id, bytes).map(Slot::Done);
        }
        // A whole file's chunk is verified in the file domain and stored only
        // as its file record.
        let whole_chunk = match object {
            CanonicalObject::ChunkRaw(chunk) if chunk.is_whole() => Some(chunk.id().clone()),
            _ => None,
        };
        match &whole_chunk {
            Some(chunk_id) => {
                validate_file_record_chunk(chunk_id.clone(), &bytes, Recipe::Whole)?;
            }
            None => {
                validate_stored_bytes(&object_id, &bytes)?;
            }
        }
        let raw = pack::raw_digest(&object_id)?;
        let mut planned = match object {
            CanonicalObject::ChunkRaw(_) => {
                self.batch_state(|batch| Ok(batch.plan.by_chunk.get(&raw).copied()))?
            }
            _ => None,
        };
        if let (Some(chunk_id), None) = (&whole_chunk, planned) {
            // A whole chunk is stored only as its file's record: one not
            // planned (its manifest is not in the batch, or a registered
            // copy proved damaged above) gets its record now, which stands
            // for its manifest too. One record per FileId in a batch.
            let file_id = layrs_core::scm::FileId::from_digest_bytes(&chunk_id.digest_bytes());
            let manifest = layrs_core::scm::FileManifest::whole(file_id, bytes_len)
                .map_err(|error| corruption(&object_id, error.to_string()))?;
            let identity = FileIdentity {
                file_id: raw,
                chunk_id: raw,
                recipe: Recipe::Whole,
                manifest_id: pack::raw_digest(&StoreObjectId::FileManifest(manifest.id().clone()))?,
            };
            let file = PlannedFile {
                identity,
                byte_length: bytes_len,
            };
            planned = self.batch_state(|batch| {
                if batch
                    .plan
                    .by_chunk
                    .values()
                    .any(|planned| planned.identity.file_id == raw)
                {
                    return Err(corruption(
                        &object_id,
                        "a batch keeps one file record per FileId",
                    ));
                }
                batch.plan.by_chunk.insert(raw, file);
                Ok(Some(file))
            })?;
        }
        let covered = matches!(object, CanonicalObject::FileManifest(_))
            && self.batch_state(|batch| Ok(batch.plan.covered_manifests.contains(&raw)))?;
        if covered {
            // Written as the alias of its chunk's file record.
            let new = self.batch_state(|batch| Ok(batch.members.insert((code, raw))))?;
            return Ok(Slot::Packed {
                object_id,
                bytes_len,
                new,
            });
        }
        let record_kind = if planned.is_some() { FILE_KIND } else { code };
        // A large record is compressed before taking the batch lock, so
        // workers compress in parallel.
        let encoded = if pack::is_large(body.len()) {
            let _span = crate::perf::span("cas.encode_large");
            Some(
                pack::EncodedBlock::single_record(record_kind, body).map_err(|error| {
                    io_error("compress CAS pack block", &self.staging_dir, error)
                })?,
            )
        } else {
            None
        };
        let (new, full) = self.batch_state(|batch| {
            if !batch.members.insert((code, raw)) {
                return Ok((false, Vec::new()));
            }
            if batch.pack.is_none() {
                let mut open = self.open_new_pack(self.inline_pack_limit())?;
                open.builder.hand_out_blocks(true);
                batch.pack = Some(open);
            }
            let Some(open) = batch.pack.as_mut() else {
                return Err(io_error(
                    "open CAS pack",
                    &self.staging_dir,
                    io::Error::other("no pack"),
                ));
            };
            let path = open.path.clone();
            let write = |error| io_error("write CAS pack", &path, error);
            let sink = &mut open.sink;
            match (planned, object) {
                (Some(planned), CanonicalObject::ChunkRaw(_)) => {
                    if planned.byte_length != bytes_len
                        || !batch.files.insert(planned.identity.file_id)
                    {
                        return Err(corruption(
                            &object_id,
                            "file record plan differs from its chunk",
                        ));
                    }
                    open.builder
                        .add_file(sink, planned.identity, body, encoded)
                        .map_err(write)?;
                }
                (_, CanonicalObject::FileManifest(manifest)) => {
                    open.builder
                        .add_record(sink, object_id.kind(), raw, body, encoded)
                        .map_err(write)?;
                    let file_raw = pack::hex_digest(
                        manifest
                            .file_id()
                            .as_str()
                            .strip_prefix("blake3:")
                            .unwrap_or_default(),
                    )
                    .ok_or_else(|| corruption(&object_id, "invalid FileId"))?;
                    open.builder
                        .add_manifest_file(file_raw, raw, manifest.byte_length());
                }
                _ => {
                    open.builder
                        .add_record(sink, object_id.kind(), raw, body, encoded)
                        .map_err(write)?;
                }
            }
            self.spill_if_over(open)?;
            Ok((true, open.builder.take_handed()))
        })?;
        // Compressed outside the lock every worker shares.
        for (index, raw) in full {
            let encoded = pack::EncodedBlock::encode(&raw);
            self.batch_state(|batch| {
                let Some(open) = batch.pack.as_mut() else {
                    return Ok(());
                };
                encoded
                    .and_then(|block| open.builder.append_encoded(&mut open.sink, index, block))
                    .map_err(|error| io_error("write CAS pack", &open.path, error))?;
                self.spill_if_over(open)
            })?;
        }
        Ok(Slot::Packed {
            object_id,
            bytes_len,
            new,
        })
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
    ) -> CasResult<InstallOutcome> {
        let byte_length = bytes.len() as u64;
        let outcome = match self.verified_existing(object_id.clone(), &bytes)? {
            Some(outcome) => outcome,
            None => {
                let prepared = self.stage_validated(self.validated(object_id.clone(), bytes)?)?;
                self.install(prepared)?
            }
        };
        let file = match object {
            CanonicalObject::FileManifest(manifest) => {
                Some((manifest.file_id().clone(), manifest.byte_length()))
            }
            _ => None,
        };
        self.batch_state(|batch| {
            batch.loose.push(LooseInstall {
                object_id,
                byte_length,
                file,
            });
            Ok(())
        })?;
        // New to SQLite even when its file already existed (an orphan of a
        // failed batch, verified above).
        Ok(InstallOutcome {
            existed: false,
            ..outcome
        })
    }

    fn batch_state<T>(&self, f: impl FnOnce(&mut PackBatch) -> CasResult<T>) -> CasResult<T> {
        let mut batch = self
            .pack_batch
            .lock()
            .map_err(|_| io_error("lock CAS batch", &self.root, io::Error::other("poisoned")))?;
        let batch = batch.get_or_insert_with(PackBatch::default);
        f(batch)
    }

    /// Seals and publishes the batch's pack (when it holds anything), after
    /// every worker finished cleanly and before the batch's durability step,
    /// and records what SQLite must register.
    pub(super) fn finish_pack_batch(&self) -> CasResult<()> {
        let (mut open, loose, history, history_clock) = self.batch_state(|batch| {
            Ok((
                batch.pack.take(),
                std::mem::take(&mut batch.loose),
                std::mem::take(&mut batch.history),
                batch.history_clock.take(),
            ))
        })?;
        if let Some(open) = &mut open {
            open.builder.hand_out_blocks(false);
        }
        if !history.is_empty() {
            if open.is_none() {
                open = Some(self.open_new_pack(self.inline_pack_limit())?);
            }
            if let Some(open) = open.as_mut() {
                let path = open.path.clone();
                // After the batch's content records, in plan order
                // (Operations, then StepObservations): copies keep this
                // order, which places a batch's history next to its Steps
                // and Views.
                for record in history {
                    open.builder
                        .add_history_record(
                            &mut open.sink,
                            record.code,
                            record.key,
                            &record.body,
                            record.sequence,
                            record.space,
                        )
                        .map_err(|error| io_error("write CAS pack", &path, error))?;
                }
            }
        }
        let mut publication = PackPublication {
            pack: None,
            inline: None,
            stats: None,
            keys: None,
            loose,
            history_clock,
        };
        if let Some(open) = open {
            let (pack, inline, stats, keys) = self.publish_pack(open)?;
            publication.pack = Some(pack);
            publication.inline = inline;
            publication.stats = Some(stats);
            publication.keys = Some(keys);
        }
        self.batch_state(|batch| {
            batch.publication = Some(publication);
            Ok(())
        })
    }

    /// Abandons the batch's pack (its staging file is removed).
    pub(super) fn abandon_pack_batch(&self) {
        if let Ok(mut batch) = self.pack_batch.lock() {
            if let Some(batch) = batch.as_mut() {
                drop(batch.pack.take());
                batch.loose.clear();
                batch.history.clear();
                batch.history_clock = None;
            }
        }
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
