//! Copies the records of the packs being merged into the new one, grouped so
//! that records alike share blocks: each kind apart, the versions of a folder
//! or of a File together, and each batch's history as it was written.
use super::*;
use pack::{Location, RecordRef, tree_delta};

/// Raw bytes the records of a merged pack share a block up to, but its Trees.
pub(in crate::scm_v1::cas) const CLUSTER_BLOCK: usize = 256 * 1024;

/// Raw bytes Trees share a block up to in a merged pack: the versions of a
/// folder compress against more of the ones before them.
pub(in crate::scm_v1::cas) const TREE_CLUSTER_BLOCK: usize = 1024 * 1024;

/// The first bytes of a File that tell which others it goes with: most edits
/// leave them as they are, and few files share them.
const FILE_START: usize = 64;

/// Which side of a record's copy failed: reading or verifying the source's
/// record (that pack is at fault), or writing the new pack (it is not).
enum CopyFailure {
    Source(CasError),
    Target(CasError),
}

impl From<CasError> for CopyFailure {
    fn from(error: CasError) -> Self {
        Self::Source(error)
    }
}

/// The first and last entry names of a Tree, as stored.
type FolderNames = Arc<(Vec<u8>, Vec<u8>)>;

/// Where a record was written.
///
/// Sources come in registration order: the order their batches were written,
/// until a consolidation of packs that were not adjacent registers older
/// records after newer ones (a locality heuristic, not a chronology).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Written {
    source: usize,
    block: u32,
    offset: u32,
}

impl Written {
    fn at(source: usize, location: Location) -> Self {
        Self {
            source,
            block: location.block,
            offset: location.offset,
        }
    }
}

/// What the versions of one folder, or of one File, mostly share.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Likeness {
    /// The names of a Tree, or of its base when it is a delta.
    Names(FolderNames),
    /// Where the first File with the same start was written, so that different
    /// files stay in the order a checkout reads them.
    Start(Written),
}

/// Where a record goes in the new pack: with its group, then with the records
/// like it, then in the order they were written.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    group: u8,
    like: Option<Likeness>,
    written: Written,
}

/// Where the first File with each start was written.
type FileStarts = HashMap<Vec<u8>, Written>;

/// The group records of kind `code` are written in: their own, but one for each
/// batch's Step, RepositoryView, Operation and StepObservations, so the ids
/// they share compress against each other.
fn group_of(code: u8) -> u8 {
    let step = pack::kind_code(StoreObjectKind::Step);
    let with_steps = code == pack::kind_code(StoreObjectKind::RepositoryView);
    if with_steps || pack::is_history_code(code) {
        step
    } else {
        code
    }
}

/// Raw bytes a block of `group` holds, in a pack of `raw_total`. A large pack
/// keeps small blocks: a cold read of one file decompresses a whole block.
fn block_target(group: u8, raw_total: u64) -> usize {
    if group == pack::kind_code(StoreObjectKind::Tree) {
        TREE_CLUSTER_BLOCK
    } else if raw_total <= CLUSTER_MAX_RAW {
        CLUSTER_BLOCK
    } else {
        pack::BLOCK_TARGET
    }
}

/// One of the packs being merged.
struct Source<'a> {
    cas: &'a NativeCas,
    catalog: &'a RegisteredCatalog,
    /// Its position in the catalog.
    position: usize,
    registered: &'a RegisteredPack,
}

impl<'a> Source<'a> {
    fn new(cas: &'a NativeCas, catalog: &'a RegisteredCatalog, position: usize) -> CasResult<Self> {
        let registered = catalog.packs.get(position).ok_or_else(|| {
            io_error(
                "consolidate CAS packs",
                &cas.objects_dir,
                io::Error::other("candidate pack is not registered"),
            )
        })?;
        Ok(Self {
            cas,
            catalog,
            position,
            registered,
        })
    }

    fn loaded(&self) -> &'a LoadedPack {
        &self.registered.pack
    }

    fn registration(&self) -> CandidatePack {
        let loaded = self.loaded();
        (
            self.registered.seq,
            loaded.name.clone(),
            loaded.index.digest,
            loaded.is_inline(),
        )
    }

    /// Why the consolidation stops at this pack. Only what its own bytes prove
    /// (corruption, a wrong id, a registered file missing) names it; a plain
    /// I/O failure (a scanner holding the file, a flaky volume) is general and
    /// retried later.
    fn failure(&self, error: CasError) -> ConsolidationFailure {
        let pack = (!matches!(error, CasError::Io { .. })).then_some(self.position);
        ConsolidationFailure { pack, error }
    }

    fn block(&self, block: u32) -> CasResult<Arc<Vec<u8>>> {
        self.catalog.block(self.cas, self.position, block)
    }

    /// The place of every record, for the source at `source` among those
    /// merged. Files go with those of the same start when `starts` is given.
    fn places(
        &self,
        source: usize,
        starts: Option<&mut FileStarts>,
    ) -> CasResult<Vec<(Place, RecordRef)>> {
        let index = &self.loaded().index;
        let names = self.folder_names()?;
        let firsts = match starts {
            Some(starts) => self.first_alike(source, starts)?,
            None => HashMap::new(),
        };
        let place = |code: u8, like: Option<Likeness>, location: Location| Place {
            group: group_of(code),
            like,
            written: Written::at(source, location),
        };
        let mut places = Vec::with_capacity(index.explicit.len() + index.files.len());
        for ordinal in 0..index.explicit.len() {
            let (code, _, location) = self.loaded().explicit(ordinal)?;
            let named = index.delta_base(ordinal).unwrap_or(ordinal);
            let like = names.get(&named).cloned().map(Likeness::Names);
            places.push((place(code, like, location), RecordRef::Explicit(ordinal)));
        }
        for (file, record) in index.files.records.iter().enumerate() {
            let like = firsts.get(&file).copied().map(Likeness::Start);
            let place = place(FILE_KIND, like, record.location);
            places.push((place, RecordRef::File(file)));
        }
        Ok(places)
    }

    /// Where the first File with the same start as each of this source was
    /// written; they are read in the order they were written, so each block
    /// once.
    fn first_alike(
        &self,
        source: usize,
        starts: &mut FileStarts,
    ) -> CasResult<HashMap<usize, Written>> {
        let loaded = self.loaded();
        let mut files = loaded
            .index
            .files
            .records
            .iter()
            .map(|record| record.location)
            .enumerate()
            .collect::<Vec<_>>();
        files.sort_unstable_by_key(|(_, location)| (location.block, location.offset));
        let mut firsts = HashMap::with_capacity(files.len());
        for (file, location) in files {
            let raw = self.block(location.block)?;
            let body = pack::record_body(&raw, location, &loaded.path)?;
            let start = body[..body.len().min(FILE_START)].to_vec();
            let written = Written::at(source, location);
            firsts.insert(file, *starts.entry(start).or_insert(written));
        }
        Ok(firsts)
    }

    /// The names of each Tree stored in full, by its ordinal; they are read in
    /// the order they were written, so each block once.
    fn folder_names(&self) -> CasResult<HashMap<usize, FolderNames>> {
        let loaded = self.loaded();
        let code = pack::kind_code(StoreObjectKind::Tree);
        let mut trees = loaded
            .index
            .explicit
            .range(code)
            .filter(|ordinal| loaded.index.delta_base(*ordinal).is_none())
            .map(|ordinal| Ok((ordinal, loaded.explicit(ordinal)?.2)))
            .collect::<CasResult<Vec<_>>>()?;
        trees.sort_unstable_by_key(|(_, location)| (location.block, location.offset));
        let mut names = HashMap::with_capacity(trees.len());
        for (ordinal, location) in trees {
            let raw = self.block(location.block)?;
            let body = pack::record_body(&raw, location, &loaded.path)?;
            // Names only place the Tree: a body without any is refused when it
            // is copied.
            let bounds = tree_binary_bounds(body).unwrap_or_default();
            names.insert(ordinal, Arc::new(bounds));
        }
        Ok(names)
    }
}

impl NativeCas {
    /// Copies every record of the `candidates` (positions in `catalog`) into
    /// `open`, each verified against its id, one held by several candidates
    /// once. Returns each candidate's registration and logical keys, for the
    /// remap.
    pub(super) fn copy_candidates(
        &self,
        catalog: &RegisteredCatalog,
        candidates: &[usize],
        open: &mut OpenPack,
    ) -> Result<(Vec<CandidatePack>, CandidateKeys), ConsolidationFailure> {
        let general = |error| ConsolidationFailure { pack: None, error };
        let sources = candidates
            .iter()
            .map(|position| Source::new(self, catalog, *position))
            .collect::<CasResult<Vec<_>>>()
            .map_err(general)?;
        let raw_total = sources
            .iter()
            .map(|source| source.loaded().index.raw_len())
            .sum();
        // Versions of a File are too far apart to share a small block.
        let mut starts = (raw_total <= CLUSTER_MAX_RAW).then(FileStarts::new);
        let read_span = crate::perf::span("cas.copy_places");
        let mut keys_of = Vec::with_capacity(sources.len());
        let mut records = Vec::new();
        for (at, source) in sources.iter().enumerate() {
            let failed = |error| source.failure(error);
            keys_of.push(source.loaded().logical_keys().map_err(failed)?);
            records.extend(source.places(at, starts.as_mut()).map_err(failed)?);
        }
        records.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        drop(read_span);
        let _span = crate::perf::span("cas.copy_records");
        let mut copier = Copier::new(open, &sources);
        let mut group = None;
        for (place, record) in records {
            if group != Some(place.group) {
                let target = block_target(place.group, raw_total);
                copier.start_group(target).map_err(general)?;
                group = Some(place.group);
            }
            let source = &sources[place.written.source];
            copier
                .copy(source, place.written.block, record)
                .map_err(|failure| match failure {
                    CopyFailure::Source(error) => source.failure(error),
                    // A write error (disk full) blames no candidate.
                    CopyFailure::Target(error) => general(error),
                })?;
            self.spill_if_over(copier.open).map_err(general)?;
        }
        Ok((sources.iter().map(Source::registration).collect(), keys_of))
    }
}

/// The new pack, and what it holds so far.
struct Copier<'a> {
    open: &'a mut OpenPack,
    /// The Files a source keeps whole.
    whole_files: HashSet<[u8; 32]>,
    explicit_written: HashSet<(u8, [u8; 32])>,
    files_written: HashMap<[u8; 32], FileIdentity>,
    /// The last large Tree written in full, which the next ones are deltas
    /// against: its id and body.
    tree_base: Option<([u8; 32], Vec<u8>)>,
}

impl<'a> Copier<'a> {
    fn new(open: &'a mut OpenPack, sources: &[Source<'_>]) -> Self {
        let whole_files = sources
            .iter()
            .flat_map(|source| source.loaded().index.files.records.iter())
            .filter(|record| record.recipe == Recipe::Whole)
            .map(|record| record.file_id)
            .collect();
        Self {
            open,
            whole_files,
            explicit_written: HashSet::new(),
            files_written: HashMap::new(),
            tree_base: None,
        }
    }

    /// Starts a block, for records that share blocks of up to `target` bytes.
    fn start_group(&mut self, target: usize) -> CasResult<()> {
        let OpenPack {
            builder,
            sink,
            path,
            ..
        } = &mut *self.open;
        builder
            .cut_block(sink)
            .map_err(|error| io_error("write CAS pack", path, error))?;
        builder.set_block_target(target);
        Ok(())
    }

    fn write(
        &mut self,
        add: impl FnOnce(&mut PackBuilder, &mut PackSink) -> io::Result<()>,
    ) -> Result<(), CopyFailure> {
        add(&mut self.open.builder, &mut self.open.sink).map_err(|error| {
            CopyFailure::Target(io_error("write CAS pack", &self.open.path, error))
        })
    }

    /// Copies one record of `source`, in its block `block`, unless an equal one
    /// was copied.
    fn copy(
        &mut self,
        source: &Source<'_>,
        block: u32,
        record: RecordRef,
    ) -> Result<(), CopyFailure> {
        let raw = source.block(block)?;
        match record {
            RecordRef::Explicit(ordinal) => {
                let (code, _, _) = source.loaded().explicit(ordinal)?;
                if pack::is_history_code(code) {
                    self.copy_history(source.loaded(), &raw, ordinal)
                } else if code == pack::kind_code(StoreObjectKind::Tree) {
                    self.copy_tree(source, &raw, ordinal)
                } else {
                    self.copy_object(source.loaded(), &raw, ordinal)
                }
            }
            RecordRef::File(file) => self.copy_file(source.loaded(), &raw, file),
        }
    }

    /// Copies a history record with its sequence and Space; a duplicate must be
    /// equal, bytes and sequence. Consolidation retires the sources: the record
    /// must decode to the id its key names, in canonical bytes, in the Space
    /// its entry names.
    fn copy_history(
        &mut self,
        loaded: &LoadedPack,
        raw: &[u8],
        ordinal: usize,
    ) -> Result<(), CopyFailure> {
        let refused = |reason: String| pack::pack_corruption(&loaded.path, reason);
        let (code, key, location) = loaded.explicit(ordinal)?;
        let entry = loaded
            .index
            .history
            .entry(ordinal)
            .ok_or_else(|| refused("history record has no entry".to_owned()))?;
        let space = loaded.index.history.space_of(entry);
        let stored = pack::record_body(raw, location, &loaded.path)?;
        let body = history_canonical(stored, &loaded.path)?;
        decode_history_record(code, key, &body, space).map_err(refused)?;
        let OpenPack {
            builder,
            sink,
            path,
            ..
        } = &mut *self.open;
        builder
            .add_history_record(
                sink,
                code,
                *key,
                &body,
                entry.sequence,
                space.map(str::to_owned),
            )
            .map_err(|error| match error.kind() {
                io::ErrorKind::InvalidData => CopyFailure::Source(refused(error.to_string())),
                _ => CopyFailure::Target(io_error("write CAS pack", path, error)),
            })?;
        Ok(())
    }

    fn copy_object(
        &mut self,
        loaded: &LoadedPack,
        raw: &[u8],
        ordinal: usize,
    ) -> Result<(), CopyFailure> {
        let (code, id, location) = loaded.explicit(ordinal)?;
        if !self.explicit_written.insert((code, *id)) {
            return Ok(());
        }
        let kind = pack::kind_of_code(code)
            .ok_or_else(|| pack::pack_corruption(&loaded.path, "unknown record kind"))?;
        let body = pack::record_body(raw, location, &loaded.path)?;
        let object = validate_pack_record(&pack::object_id_of(kind, id)?, body)?;
        self.write(|builder, sink| builder.add_record(sink, kind, *id, body, None))?;
        if let CanonicalObject::FileManifest(manifest) = &object {
            let file_id = manifest.file_id().digest_bytes();
            let length = manifest.byte_length();
            self.open.builder.add_manifest_file(file_id, *id, length);
        }
        Ok(())
    }

    /// Copies a Tree: as a delta against the last large one written in full when
    /// little differs, else in full. A delta already against that one is copied
    /// as it is, its block having passed its registered hash; any other Tree is
    /// rebuilt and decoded first.
    fn copy_tree(
        &mut self,
        source: &Source<'_>,
        raw: &[u8],
        ordinal: usize,
    ) -> Result<(), CopyFailure> {
        let loaded = source.loaded();
        let (code, id, location) = loaded.explicit(ordinal)?;
        if !self.explicit_written.insert((code, *id)) {
            return Ok(());
        }
        if let Some(base) = self.written_base(loaded, ordinal) {
            let delta = pack::record_body(raw, location, &loaded.path)?;
            return self.write(|builder, sink| builder.add_tree_delta(sink, *id, base, delta));
        }
        let kind = StoreObjectKind::Tree;
        let body = loaded.explicit_body(raw, ordinal, |block| source.block(block))?;
        validate_pack_record(&pack::object_id_of(kind, id)?, &body)?;
        let delta = self.tree_base.as_ref().and_then(|(base, base_body)| {
            tree_delta::encode(base_body, &body).map(|delta| (*base, delta))
        });
        if let Some((base, delta)) = delta {
            return self.write(|builder, sink| builder.add_tree_delta(sink, *id, base, &delta));
        }
        self.write(|builder, sink| builder.add_record(sink, kind, *id, &body, None))?;
        if tree_delta::can_be_base(&body) {
            self.tree_base = Some((*id, body.into_owned()));
        }
        Ok(())
    }

    /// The base of the Tree at `ordinal`, when it is a delta against
    /// `tree_base`.
    fn written_base(&self, loaded: &LoadedPack, ordinal: usize) -> Option<[u8; 32]> {
        let (written, _) = self.tree_base.as_ref()?;
        let (_, base, _) = loaded
            .index
            .explicit
            .get(loaded.index.delta_base(ordinal)?)?;
        (written == base).then_some(*base)
    }

    /// Copies a file record. A File may be kept whole by one source and in
    /// fixed chunks by another (received): only the whole one stays a file
    /// record, whichever comes first, and both identities are kept.
    fn copy_file(
        &mut self,
        loaded: &LoadedPack,
        raw: &[u8],
        file: usize,
    ) -> Result<(), CopyFailure> {
        let record = loaded.index.files.records[file];
        let identity = FileIdentity {
            file_id: record.file_id,
            chunk_id: record.chunk_id,
            recipe: record.recipe,
            manifest_id: loaded.alias_manifest_digest(file)?,
        };
        let split = record.recipe != Recipe::Whole && self.whole_files.contains(&record.file_id);
        match self.files_written.get(&record.file_id) {
            Some(written) if *written == identity => return Ok(()),
            Some(_) if !split => {
                return Err(CopyFailure::Source(pack::pack_corruption(
                    &loaded.path,
                    "one FileId has two different file records",
                )));
            }
            _ => {}
        }
        let (_, chunk_id) = loaded.alias_ids(file)?;
        let body = pack::record_body(raw, record.location, &loaded.path)?;
        validate_file_record_chunk(chunk_id, body, record.recipe)?;
        if split {
            return self.copy_split_file(loaded, file, identity, body);
        }
        self.write(|builder, sink| builder.add_file(sink, identity, body, None))?;
        self.files_written.insert(record.file_id, identity);
        Ok(())
    }

    /// Copies the chunk and the manifest a file record stands for as explicit
    /// records.
    fn copy_split_file(
        &mut self,
        loaded: &LoadedPack,
        file: usize,
        identity: FileIdentity,
        body: &[u8],
    ) -> Result<(), CopyFailure> {
        let (chunk, manifest) = (StoreObjectKind::ChunkRaw, StoreObjectKind::FileManifest);
        let (chunk_id, manifest_id) = (identity.chunk_id, identity.manifest_id);
        if self
            .explicit_written
            .insert((pack::kind_code(chunk), chunk_id))
        {
            self.write(|builder, sink| builder.add_record(sink, chunk, chunk_id, body, None))?;
        }
        if self
            .explicit_written
            .insert((pack::kind_code(manifest), manifest_id))
        {
            let object = CanonicalObject::FileManifest(loaded.alias_manifest(file)?);
            let encoded = encode_object(&object)?;
            self.write(|builder, sink| {
                builder.add_record(sink, manifest, manifest_id, &encoded, None)
            })?;
            let length = body.len() as u64;
            self.open
                .builder
                .add_manifest_file(identity.file_id, manifest_id, length);
        }
        Ok(())
    }
}
