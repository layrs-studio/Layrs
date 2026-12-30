//! Writes a pack: its records into blocks, then the metadata.
use super::super::keys::{Key, PackKeys, keys_of};
use super::blocks::write_table;
use super::history::HistoryRecord;
use super::metadata::Checked;
use super::*;
use std::collections::{BTreeMap, HashMap};

/// A pack being written, streamed.
pub(crate) struct PackBuilder {
    /// Raw bytes records share a block up to (`BLOCK_TARGET`, or more for a
    /// consolidated pack: `set_block_target`).
    block_target: usize,
    /// The open block.
    block: Vec<u8>,
    /// The blocks written.
    blocks: Vec<BlockInfo>,
    /// The index of the open block.
    open_index: u32,
    /// Full blocks for the caller to encode, then `append_encoded`
    /// (`hand_out_blocks`); `None`: they are encoded here.
    handed: Option<Vec<(u32, Vec<u8>)>>,
    /// Blocks encoded before an earlier one was: written after it.
    early: BTreeMap<u32, EncodedBlock>,
    explicit: Vec<(u8, [u8; 32], Location)>,
    /// The file records, each with its manifest's id.
    files: Vec<(FileRecord, [u8; 32])>,
    /// The FileId, id and length of each explicit manifest.
    manifests: Vec<([u8; 32], [u8; 32], u64)>,
    /// The Trees written as deltas: (id, base's id).
    tree_deltas: Vec<([u8; 32], [u8; 32])>,
    /// The history records, by (kind code, key): a second copy must equal the
    /// first (consolidation).
    history: HashMap<(u8, [u8; 32]), HistoryRecord>,
}

/// What `PackBuilder::finish` wrote, for the reread check and registration.
#[derive(Debug)]
pub(crate) struct SealedPack {
    pub(crate) digest: [u8; 32],
    /// Its keys row, registered with it.
    pub(crate) keys: PackKeys,
}

impl PackBuilder {
    pub(crate) fn start(out: &mut impl Write) -> io::Result<Self> {
        out.write_all(&header_bytes())?;
        Ok(Self {
            block_target: BLOCK_TARGET,
            block: Vec::with_capacity(BLOCK_TARGET),
            blocks: Vec::new(),
            open_index: 0,
            handed: None,
            early: BTreeMap::new(),
            explicit: Vec::new(),
            files: Vec::new(),
            manifests: Vec::new(),
            tree_deltas: Vec::new(),
            history: HashMap::new(),
        })
    }

    /// One history record: an Operation or a StepObservation, keyed by its
    /// derived key, with its sequence and Space. A second copy of a key is
    /// not written again when its sequence and bytes are equal (`Ok(false)`),
    /// and is refused (`InvalidData`) when they differ: one of two
    /// conflicting copies is never chosen.
    pub(crate) fn add_history_record(
        &mut self,
        out: &mut impl Write,
        code: u8,
        key: [u8; 32],
        body: &[u8],
        sequence: u64,
        space: Option<String>,
    ) -> io::Result<bool> {
        if !is_history_code(code) {
            return Err(io::Error::other("not a kind of history record"));
        }
        if sequence == 0 || sequence > i64::MAX as u64 {
            return Err(io::Error::other("a history sequence is positive"));
        }
        // Readers refuse a canonical form past the record limit: so does the
        // writer, before encoding.
        let limit = max_record_body(code);
        if body.len() > limit {
            return Err(io::Error::other(
                "a history record exceeds the pack record limit",
            ));
        }
        let stored = encode_value_binary(body, None)
            .ok_or_else(|| io::Error::other("a history record is not JSON"))?;
        if decode_value_binary(&stored, None, limit as u64).as_deref() != Some(body) {
            return Err(io::Error::other("a history record does not decode back"));
        }
        let record = HistoryRecord {
            sequence,
            space,
            body: blake3::hash(body),
        };
        if let Some(copy) = self.history.get(&(code, key)) {
            if *copy == record {
                return Ok(false);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "two copies of a history record differ",
            ));
        }
        let location = self.place(out, code, &stored, None)?;
        self.explicit.push((code, key, location));
        self.history.insert((code, key), record);
        Ok(true)
    }

    /// Leaves the encoding of full blocks to the caller, who shares this
    /// builder under a lock (`take_handed`), or takes it back.
    pub(crate) fn hand_out_blocks(&mut self, hand_out: bool) {
        self.handed = hand_out.then(Vec::new);
    }

    pub(crate) fn take_handed(&mut self) -> Vec<(u32, Vec<u8>)> {
        self.handed.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Writes the encoded block `index` once every block before it is.
    pub(crate) fn append_encoded(
        &mut self,
        out: &mut impl Write,
        index: u32,
        block: EncodedBlock,
    ) -> io::Result<()> {
        self.early.insert(index, block);
        while let Some(block) = self.early.remove(&(self.blocks.len() as u32)) {
            let end = self.blocks.last().map_or(HEADER_LEN, BlockInfo::end);
            self.blocks.push(block.append(out, end)?);
        }
        Ok(())
    }

    /// The open block's index, now closed.
    fn close_index(&mut self) -> io::Result<u32> {
        let index = self.open_index;
        self.open_index = index
            .checked_add(1)
            .ok_or_else(|| io::Error::other("too many blocks in a pack"))?;
        Ok(index)
    }

    /// Ends the block being filled: the next record starts a new one.
    pub(crate) fn cut_block(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.block.is_empty() {
            return Ok(());
        }
        let raw = std::mem::replace(&mut self.block, Vec::with_capacity(BLOCK_TARGET));
        let index = self.close_index()?;
        if let Some(handed) = &mut self.handed {
            handed.push((index, raw));
            return Ok(());
        }
        self.append_encoded(out, index, EncodedBlock::encode(&raw)?)
    }

    /// Lets records share blocks of up to `target` raw bytes (at most a
    /// record's limit, which every reader accepts as a block): a
    /// consolidated pack whose versions of one folder sit together compresses
    /// them against each other.
    pub(crate) fn set_block_target(&mut self, target: usize) {
        self.block_target = target.clamp(BLOCK_TARGET, MAX_RECORD_BYTES);
    }

    /// Appends one record and returns where it is. A large body is encoded
    /// here unless the caller already did (`encoded`, outside any lock).
    fn place(
        &mut self,
        out: &mut impl Write,
        kind: u8,
        body: &[u8],
        encoded: Option<EncodedBlock>,
    ) -> io::Result<Location> {
        if body.is_empty() || body.len() > max_record_body(kind) {
            return Err(io::Error::other(
                "a record is empty or exceeds the pack record limit",
            ));
        }
        let length = body.len() as u32;
        if body.len() > self.block_target {
            // Ending the open one first keeps every block index final once assigned.
            self.cut_block(out)?;
            let block = match encoded {
                Some(block) => block,
                None => EncodedBlock::encode(body)?,
            };
            let index = self.close_index()?;
            self.append_encoded(out, index, block)?;
            return Ok(Location {
                block: index,
                offset: 0,
                length,
            });
        }
        if self.block.len() + body.len() > self.block_target {
            self.cut_block(out)?;
        }
        let offset = self.block.len() as u32;
        self.block.extend_from_slice(body);
        Ok(Location {
            block: self.open_index,
            offset,
            length,
        })
    }

    pub(crate) fn add_record(
        &mut self,
        out: &mut impl Write,
        kind: StoreObjectKind,
        id: [u8; 32],
        body: &[u8],
        encoded: Option<EncodedBlock>,
    ) -> io::Result<()> {
        let code = kind_code(kind);
        let location = self.place(out, code, body, encoded)?;
        self.explicit.push((code, id, location));
        Ok(())
    }

    /// The Tree `id` as `delta` against the Tree `base`, which this pack holds
    /// in full.
    pub(crate) fn add_tree_delta(
        &mut self,
        out: &mut impl Write,
        id: [u8; 32],
        base: [u8; 32],
        delta: &[u8],
    ) -> io::Result<()> {
        let code = kind_code(StoreObjectKind::Tree);
        let location = self.place(out, code, delta, None)?;
        self.explicit.push((code, id, location));
        self.tree_deltas.push((id, base));
        Ok(())
    }

    /// An explicit manifest record, `body` its bytes, with its FileId section
    /// entry.
    pub(crate) fn add_manifest(
        &mut self,
        out: &mut impl Write,
        manifest: &FileManifest,
        body: &[u8],
        encoded: Option<EncodedBlock>,
    ) -> io::Result<()> {
        let id = manifest.id().digest_bytes();
        self.add_record(out, StoreObjectKind::FileManifest, id, body, encoded)?;
        let file_id = manifest.file_id().digest_bytes();
        self.manifests.push((file_id, id, manifest.byte_length()));
        Ok(())
    }

    /// One file record: the raw bytes of a single-chunk File, keyed by its
    /// FileId, standing for its chunk and its recipe manifest.
    pub(crate) fn add_file(
        &mut self,
        out: &mut impl Write,
        identity: FileIdentity,
        body: &[u8],
        encoded: Option<EncodedBlock>,
    ) -> io::Result<()> {
        if identity.recipe == Recipe::Whole && identity.chunk_id != identity.file_id {
            return Err(io::Error::other(
                "a whole file record is named by its FileId",
            ));
        }
        let location = self.place(out, FILE_KIND, body, encoded)?;
        self.files
            .push((FileRecord::new(&identity, location), identity.manifest_id));
        Ok(())
    }

    /// Ends the last block, then writes the metadata and its length.
    pub(crate) fn finish(mut self, out: &mut impl Write) -> io::Result<SealedPack> {
        self.cut_block(out)?;
        if self.blocks.len() != self.open_index as usize {
            return Err(io::Error::other("a block of the pack was never encoded"));
        }
        let (metadata, keys) = self.metadata().map_err(io::Error::other)?;
        let digest = blake3::hash(&metadata).into();
        let keys = PackKeys::build(keys, &digest)?;
        out.write_all(&metadata)?;
        out.write_all(&(metadata.len() as u64).to_le_bytes())?;
        Ok(SealedPack { digest, keys })
    }

    /// The metadata, each section in the order `decode` reads them, and every
    /// key the pack answers for.
    fn metadata(self) -> Checked<(Vec<u8>, Vec<Key>)> {
        let (records, manifest_ids): (Vec<_>, Vec<_>) = self.files.into_iter().unzip();
        let explicit = ExplicitRecords::build(self.explicit)?;
        let history = HistorySection::build(&self.history, &explicit)?;
        let manifests = ManifestFiles::build(&self.manifests, &explicit)?;
        let tree_deltas = TreeDeltas::build(&self.tree_deltas, &explicit)?;
        let files = records.iter().zip(&manifest_ids);
        let keys = keys_of(&explicit, &history.spaces, files, &manifests);
        let files = FileRecords::build(records, &explicit)?;
        let mut metadata = Vec::new();
        write_table(&self.blocks, &mut metadata);
        explicit.write(&mut metadata);
        files.write(&mut metadata);
        manifests.write(&explicit, &mut metadata);
        history.write(&mut metadata);
        tree_deltas.write(&mut metadata);
        Ok((metadata, keys))
    }
}

/// Rereads a sealed pack: its metadata must have the digest written, and every
/// block the hash that metadata gives it.
pub(crate) fn verify_written(
    source: PackSource<'_>,
    path: &Path,
    sealed: &SealedPack,
) -> CasResult<PackIndex> {
    let index = load(source, path)?;
    if index.digest != sealed.digest {
        return Err(pack_corruption(
            path,
            "pack reread differs from the written one",
        ));
    }
    for block in 0..index.blocks.len() {
        read_block(source, path, &index, block as u32)?;
    }
    Ok(index)
}
