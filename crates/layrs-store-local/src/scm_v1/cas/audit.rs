//! Checks every registered copy at its own place, for scrub and fsck.
use super::pack::{self, FILE_KIND};
use super::*;
use layrs_core::scm::FileId;
use rusqlite::Connection;
use std::borrow::Cow;
use std::collections::HashMap;

impl LoadedPack {
    /// The keys row this pack's index gives: what its builder wrote when it
    /// sealed it (`PackBuilder::keys`), rebuilt from the index (each file
    /// record's alias manifest rebuilt and hashed) and, for history records,
    /// from their bodies, read from blocks checked against their registered
    /// hashes.
    fn rebuild_keys(
        &self,
        cas: &NativeCas,
        rice_bits: u8,
        authorize: &mut dyn FnMut(u64) -> bool,
    ) -> CasResult<RebuiltKeys> {
        use super::keys::{self, Ordinal, SectionEntry};
        let index = &self.index;
        let vanished = || pack::pack_corruption(&self.path, "pack record vanished");
        let explicit: Vec<(u8, [u8; 32])> = (0..index.explicit_count())
            .map(|ordinal| {
                index
                    .explicit(ordinal)
                    .map(|(code, id, _)| (code, *id))
                    .ok_or_else(vanished)
            })
            .collect::<CasResult<_>>()?;
        let manifests: Vec<[u8; 32]> = (0..index.files.len())
            .map(|file| self.alias_manifest_digest(file))
            .collect::<CasResult<_>>()?;
        let mut ordinals = Vec::with_capacity(explicit.len() + 2 * index.files.len());
        let mut tagged = Vec::with_capacity(explicit.len() + 3 * index.files.len());
        let history: std::collections::HashMap<u32, &pack::HistoryEntry> = index
            .history
            .iter()
            .map(|entry| (entry.ordinal, entry))
            .collect();
        // The history records' logical digests, from their bodies: block by
        // block (one held at a time), each block authorized for the bytes of
        // its history records only (a block may hold content too, which the
        // audit charges elsewhere) and checked against its registered hash.
        let mut by_block: Vec<(u32, u32, u8, pack::Location)> = index
            .history
            .iter()
            .map(|entry| {
                let (code, _, location) = index
                    .explicit(entry.ordinal as usize)
                    .ok_or_else(vanished)?;
                Ok((location.block, entry.ordinal, code, location))
            })
            .collect::<CasResult<_>>()?;
        by_block.sort_unstable_by_key(|(block, ordinal, _, _)| (*block, *ordinal));
        let file = if self.image.is_none() && !by_block.is_empty() {
            match self.open(cas) {
                Ok(file) => Some(file),
                Err(error) => return Ok(RebuiltKeys::HistoryUnreadable(error)),
            }
        } else {
            None
        };
        let mut digests: HashMap<u32, [u8; 32]> = HashMap::with_capacity(history.len());
        for group in by_block.chunk_by(|left, right| left.0 == right.0) {
            let block = group[0].0;
            let bytes: u64 = group
                .iter()
                .map(|(_, _, _, location)| u64::from(location.length))
                .sum();
            if !authorize(bytes) {
                return Ok(RebuiltKeys::Incomplete);
            }
            let read = match (&self.image, &file) {
                (Some(image), _) => {
                    pack::read_block_from(pack::PackSource::Image(image), &self.path, index, block)
                }
                (None, Some(file)) => pack::read_block(file.file(), &self.path, index, block),
                (None, None) => Err(vanished()),
            }
            .and_then(|raw| pack::check_block_hash(index, block, &raw, &self.path).map(|()| raw));
            #[cfg(any(test, feature = "test-support"))]
            BLOCKS_READ.with(|count| count.set(count.get() + 1));
            let raw = match read {
                Ok(raw) => raw,
                Err(error) => return Ok(RebuiltKeys::HistoryUnreadable(error)),
            };
            // The canonical forms are larger than the stored bodies: their
            // growth is authorized before they are built.
            let mut bodies = Vec::with_capacity(group.len());
            let mut extra = 0_u64;
            for (_, ordinal, code, location) in group {
                // A sound block whose record disagrees with its index is
                // damage, not a keys row problem.
                let body = match pack::record_body(&raw, *location, *code, &self.path) {
                    Ok(body) => body,
                    Err(error) => return Ok(RebuiltKeys::HistoryUnreadable(error)),
                };
                let Some(expanded) = binary_expanded_len(*code, None, body) else {
                    return Ok(RebuiltKeys::HistoryUnreadable(pack::pack_corruption(
                        &self.path,
                        "binary history record does not walk",
                    )));
                };
                extra = extra.saturating_add(expanded.saturating_sub(body.len() as u64));
                bodies.push((*ordinal, body));
            }
            if extra > 0 && !authorize(extra) {
                return Ok(RebuiltKeys::Incomplete);
            }
            for (ordinal, body) in bodies {
                let canonical = match history_canonical(body, &self.path) {
                    Ok(canonical) => canonical,
                    Err(error) => return Ok(RebuiltKeys::HistoryUnreadable(error)),
                };
                digests.insert(ordinal, pack::history_digest(&canonical));
            }
        }
        for (ordinal, (code, id)) in explicit.iter().enumerate() {
            match history.get(&(ordinal as u32)) {
                Some(entry) => ordinals.push(Ordinal::History {
                    kind_code: *code,
                    id,
                    sequence: entry.sequence,
                    space: index.space_of(entry),
                    digest: digests.get(&(ordinal as u32)).ok_or_else(vanished)?,
                }),
                None => ordinals.push(Ordinal::Explicit {
                    kind_code: *code,
                    id,
                }),
            }
            tagged.push(keys::explicit_key(*code, id));
        }
        for space in &index.spaces {
            tagged.push(keys::space_history_key(space));
        }
        for (record, manifest_id) in index.files.iter().zip(&manifests) {
            ordinals.push(Ordinal::ChunkAlias {
                file_id: &record.file_id,
                chunk_id: &record.chunk_id,
                recipe: record.recipe.code(),
                length: u64::from(record.location.length),
            });
            ordinals.push(Ordinal::ManifestAlias {
                file_id: &record.file_id,
                manifest_id,
            });
            tagged.push(keys::key(keys::FILE_RECORD_TAG, &record.file_id));
            if record.recipe != pack::Recipe::Whole {
                tagged.push(keys::key(keys::CHUNK_ALIAS_TAG, &record.chunk_id));
            }
            tagged.push(keys::key(keys::MANIFEST_ALIAS_TAG, manifest_id));
        }
        let section: Vec<SectionEntry<'_>> = index
            .fileid_section
            .iter()
            .map(|entry| SectionEntry {
                file_id: &entry.file_id,
                manifest_position: entry.manifest,
                length: entry.byte_length,
            })
            .collect();
        for entry in &index.fileid_section {
            tagged.push(keys::key(keys::FILEID_SECTION_TAG, &entry.file_id));
        }
        keys::PackKeys::build(&ordinals, &section, tagged, rice_bits)
            .map(RebuiltKeys::Keys)
            .map_err(|error| pack::pack_corruption(&self.path, error.to_string()))
    }
}

/// What `keys_row_problems` found.
pub(crate) struct KeysRowCheck {
    /// Keys rows that differ from their pack.
    pub(crate) problems: Vec<(PathBuf, String)>,
    /// Packs whose history blocks or records could not be read, failed their
    /// hash, or do not decode to rebuild their row: corruption, not a row
    /// problem.
    pub(crate) corrupt: Vec<(PathBuf, CasError)>,
    /// Whether every row was checked within the budget.
    pub(crate) complete: bool,
}

/// What rebuilding a keys row gave.
pub(crate) enum RebuiltKeys {
    Keys(super::keys::PackKeys),
    /// The budget stopped it.
    Incomplete,
    /// A history block or record could not be read, failed its hash, or
    /// does not decode.
    HistoryUnreadable(CasError),
}

/// One physical copy an audit checked: a pack record or a loose object.
#[derive(Debug)]
pub(crate) struct AuditedCopy {
    pub(crate) path: PathBuf,
    /// The object id (for a file record: its chunk), or the pack itself.
    pub(crate) object: String,
    pub(crate) message_prefix: String,
    pub(crate) result: CasResult<()>,
    /// The whole registered pack is unreadable (its records unnamed).
    pub(crate) pack_level: bool,
    /// One block failed its registered hash: reported for the block, not
    /// counted as a copy.
    pub(crate) block_level: bool,
}

/// An audit's next step: the bytes it is about to read and decode (so the
/// auditor authorizes them first, against its budgets), or a copy checked.
#[derive(Debug)]
pub(crate) enum AuditEvent {
    /// One pack block: its records' canonical bytes split into envelope
    /// (decoded) and chunk (hashed) bytes, from the validated index.
    Block {
        envelope_bytes: u64,
        chunk_bytes: u64,
    },
    /// One registered loose object of `bytes` canonical bytes.
    Loose {
        envelope: bool,
        bytes: u64,
    },
    Copy(AuditedCopy),
}

impl NativeCas {
    /// Scrub of the registered packs (`audit_registered`; loose files are
    /// walked by `scrub` itself).
    pub(super) fn scrub_registered(
        &self,
        catalog: &RegisteredCatalog,
        report: &mut CasScrubReport,
    ) {
        catalog.audit_registered(self, false, |event| {
            let AuditEvent::Copy(copy) = event else {
                return true;
            };
            if !copy.block_level {
                report.checked_objects += 1;
            }
            if let Err(error) = copy.result {
                report.issues.push(CasScrubIssue {
                    path: copy.path,
                    code: error.code(),
                    message: format!("{}{error}", copy.message_prefix),
                });
            }
            true
        });
    }
}

impl RegisteredCatalog {
    /// Verifies every registered physical copy at its own place, never
    /// through the lookup by id (a sound copy elsewhere cannot hide a
    /// damaged one), from the metadata on disk now (never the process
    /// cache): each registered pack's metadata against its registered digest
    /// and entry count, then every block decompressed and every record
    /// verified; with `loose`, every registered loose object. A damaged
    /// block names every record whose index entry points into it; an
    /// unreadable pack is one copy (its records are then named by
    /// reachability, as `git fsck` does). Unregistered pack files are not
    /// present and are not checked. `visit` returns `false` to stop.
    pub(crate) fn audit_registered(
        &self,
        cas: &NativeCas,
        loose: bool,
        mut event: impl FnMut(AuditEvent) -> bool,
    ) {
        let unreadable = |path: PathBuf, name: &OsStr, error: CasError| {
            AuditEvent::Copy(AuditedCopy {
                path,
                object: name.to_string_lossy().into_owned(),
                message_prefix: String::new(),
                result: Err(error),
                pack_level: true,
                block_level: false,
            })
        };
        for row in &self.rows {
            let path = row.location(cas);
            // An audit catalog already holds this pack's fresh metadata (or
            // why it is unreadable); any other catalog is reread now.
            let loaded = if self.fresh {
                match self.packs.iter().find(|pack| pack.seq == row.seq) {
                    Some(pack) => Ok(Arc::clone(&pack.pack)),
                    None => Err(self
                        .damaged
                        .iter()
                        .find(|(seq, _)| *seq == row.seq)
                        .map(|(_, error)| error.clone())
                        .unwrap_or_else(|| {
                            pack::pack_corruption(&path, "registered pack is unreadable")
                        })),
                }
            } else {
                row.load(cas, &PacksDirectory::default(), true)
                    .and_then(|pack| {
                        check_registration(&pack, &row.name, &row.digest, row.entries)
                            .map(|()| pack)
                    })
            };
            let loaded = match loaded {
                Ok(loaded) => loaded,
                Err(error) => {
                    if !event(unreadable(path, &row.name, error)) {
                        return;
                    }
                    continue;
                }
            };
            let mut blocks = AuditedBlocks::open(cas, &loaded);
            for (block, records) in loaded.index.records_by_block().into_iter().enumerate() {
                let (mut envelope_bytes, mut chunk_bytes) = (0_u64, 0_u64);
                for record in &records {
                    match record {
                        pack::RecordRef::Explicit(ordinal) => {
                            if let Some((kind, _, location)) = loaded.index.explicit(*ordinal) {
                                let length = u64::from(location.length);
                                if kind == pack::kind_code(StoreObjectKind::ChunkRaw) {
                                    chunk_bytes += length;
                                } else {
                                    envelope_bytes += length;
                                }
                            }
                        }
                        pack::RecordRef::File(file) => {
                            chunk_bytes += u64::from(loaded.index.files[*file].location.length);
                        }
                    }
                }
                if !event(AuditEvent::Block {
                    envelope_bytes,
                    chunk_bytes,
                }) {
                    return;
                }
                let raw = blocks.read(block as u32);
                // The block against its registered hash, which commits to
                // its history records' bytes. A failure is reported once for
                // the block and fails its history records; its content
                // records are still checked against their ids.
                let hash = match &raw {
                    Ok(raw) => {
                        pack::check_block_hash(&loaded.index, block as u32, raw, &loaded.path)
                    }
                    Err(_) => Ok(()),
                };
                if let Err(error) = &hash {
                    let copy = AuditedCopy {
                        path: loaded.path.clone(),
                        object: format!("block {block}"),
                        message_prefix: String::new(),
                        result: Err(error.clone()),
                        pack_level: false,
                        block_level: true,
                    };
                    if !event(AuditEvent::Copy(copy)) {
                        return;
                    }
                }
                for record in records {
                    // A delta is rebuilt and a binary record expands when
                    // decoded: the auditor authorizes each first. History
                    // records are decoded and charged by fsck's history visit,
                    // not here.
                    let mut authorized = |envelope_bytes: u64| {
                        envelope_bytes == 0
                            || event(AuditEvent::Block {
                                envelope_bytes,
                                chunk_bytes: 0,
                            })
                    };
                    if !authorized(blocks.rebuild_cost(record, block as u32)) {
                        return;
                    }
                    let body = raw
                        .as_ref()
                        .map_err(Clone::clone)
                        .and_then(|raw| blocks.body(raw, record));
                    let expansion = body
                        .as_ref()
                        .map_or(0, |body| content_expansion(&loaded, record, body));
                    if !authorized(expansion) {
                        return;
                    }
                    let (object, name, result) = scrub_record(&loaded, record, body, hash.as_ref());
                    let copy = AuditedCopy {
                        path: loaded.path.clone(),
                        object,
                        message_prefix: format!("{name}: "),
                        result,
                        pack_level: false,
                        block_level: false,
                    };
                    if !event(AuditEvent::Copy(copy)) {
                        return;
                    }
                }
            }
        }
        if !loose {
            return;
        }
        for (digest, entry) in &self.loose {
            let chunk = entry.kind == pack::kind_code(StoreObjectKind::ChunkRaw);
            if !event(AuditEvent::Loose {
                envelope: !chunk,
                bytes: entry.byte_length,
            }) {
                return;
            }
            let audited = pack::kind_of_code(entry.kind)
                .ok_or_else(|| pack::pack_corruption(&self_path(), "loose object kind"))
                .and_then(|kind| pack::object_id_of(kind, digest))
                .and_then(|id| {
                    let path = cas.object_path(&id)?;
                    let missing = |error| match error {
                        CasError::NotFound { .. } => {
                            corruption(&id, "registered loose object is missing")
                        }
                        other => other,
                    };
                    // A chunk is streamed and hashed, never held whole.
                    let length = match &id {
                        StoreObjectId::ChunkRaw(_) => {
                            cas.stream_loose_chunk(&id, &mut |_| {}).map_err(missing)
                        }
                        _ => cas
                            .read_loose(&id)
                            .map_err(missing)
                            .and_then(|object| Ok(encode_object(&object)?.len() as u64)),
                    };
                    let result = length.and_then(|length| {
                        if length == entry.byte_length {
                            Ok(())
                        } else {
                            Err(corruption(&id, "loose object length differs from its row"))
                        }
                    });
                    Ok((id.to_string(), path, result))
                });
            let copy = match audited {
                Ok((object, path, result)) => AuditedCopy {
                    path,
                    message_prefix: format!("{object}: "),
                    object,
                    result,
                    pack_level: false,
                    block_level: false,
                },
                Err(error) => AuditedCopy {
                    path: self_path(),
                    object: pack::digest_text(digest),
                    message_prefix: String::new(),
                    result: Err(error),
                    pack_level: false,
                    block_level: false,
                },
            };
            if !event(AuditEvent::Copy(copy)) {
                return;
            }
        }
    }

    /// Each readable registered pack whose keys row is missing, bound to
    /// another index, fails its checksum, or differs from what its index gives,
    /// with why. The rows of unreadable packs cannot be checked against
    /// anything. Every readable pack's keys row is checked against its index
    /// and its history bodies, read under `authorize` (fsck's budget): the row
    /// problems, the packs whose history blocks are damaged (corruption, not a
    /// row problem), and whether the budget stopped the check.
    pub(crate) fn keys_row_problems(
        &self,
        connection: &Connection,
        cas: &NativeCas,
        authorize: &mut dyn FnMut(u64) -> bool,
    ) -> CasResult<KeysRowCheck> {
        let mut statement = connection
            .prepare(
                "SELECT layout_digest,keys_digest,key_count,rice_bits,group_digests,filter,checksum \
                 FROM cas_pack_keys WHERE pack_seq=?1",
            )
            .map_err(sql_error)?;
        let mut problems = Vec::new();
        let mut corrupt = Vec::new();
        for registered in &self.packs {
            let path = registered.pack.path.clone();
            let Some(row) = self.rows.iter().find(|row| row.seq == registered.seq) else {
                continue;
            };
            let stored = statement
                .query_row([registered.seq], |stored| {
                    Ok((
                        stored.get::<_, Vec<u8>>(0)?,
                        stored.get::<_, Vec<u8>>(1)?,
                        stored.get::<_, i64>(2)?,
                        stored.get::<_, i64>(3)?,
                        stored.get::<_, Vec<u8>>(4)?,
                        stored.get::<_, Vec<u8>>(5)?,
                        stored.get::<_, Vec<u8>>(6)?,
                    ))
                })
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    error => Err(error),
                })
                .map_err(sql_error)?;
            let Some((layout, keys_digest, count, bits, groups, filter, checksum)) = stored else {
                problems.push((path, "registered pack has no keys row".to_owned()));
                continue;
            };
            if layout != row.digest {
                problems.push((path, "keys row is bound to another index".to_owned()));
                continue;
            }
            let (Ok(keys_digest), Ok(key_count), Ok(rice_bits)) = (
                <[u8; 32]>::try_from(keys_digest.as_slice()),
                u64::try_from(count),
                u8::try_from(bits),
            ) else {
                problems.push((path, "keys row is malformed".to_owned()));
                continue;
            };
            let stored = super::keys::PackKeys {
                key_count,
                rice_bits,
                keys_digest,
                group_digests: groups,
                filter,
            };
            let layout: [u8; 32] = match layout.as_slice().try_into() {
                Ok(layout) => layout,
                Err(_) => {
                    problems.push((path, "keys row is malformed".to_owned()));
                    continue;
                }
            };
            if stored.checksum(&layout)[..] != checksum[..] {
                problems.push((path, "keys row checksum differs".to_owned()));
                continue;
            }
            match registered.pack.rebuild_keys(cas, rice_bits, authorize) {
                Ok(RebuiltKeys::Keys(rebuilt)) if rebuilt == stored => {}
                Ok(RebuiltKeys::Keys(_)) => {
                    problems.push((path, "keys row differs from the pack's index".to_owned()))
                }
                Ok(RebuiltKeys::Incomplete) => {
                    return Ok(KeysRowCheck {
                        problems,
                        corrupt,
                        complete: false,
                    });
                }
                Ok(RebuiltKeys::HistoryUnreadable(error)) => corrupt.push((path, error)),
                // Any other failure is a row problem.
                Err(error) => problems.push((path, error.to_string())),
            }
        }
        // An unreadable pack's row cannot be checked against its index, but it
        // must exist and check: without it, every negative answer about the
        // Store is unknown.
        for (seq, _) in &self.damaged {
            if self.damaged_filters.contains_key(seq) {
                continue;
            }
            let path = self
                .rows
                .iter()
                .find(|row| row.seq == *seq)
                .map_or_else(|| cas.objects_dir.join(PACKS_DIR), |row| row.location(cas));
            problems.push((
                path,
                "unreadable pack has no usable keys row: no absence can be proven beside it"
                    .to_owned(),
            ));
        }
        Ok(KeysRowCheck {
            problems,
            corrupt,
            complete: true,
        })
    }

    /// Whether an unreadable registered pack may hold a manifest of `file`
    /// (its keys row does not exclude it): `false` on a sound catalog.
    pub(crate) fn file_may_be_unreadable(&self, file: &FileId) -> bool {
        self.unknown_to(|| Ok(file_keys(file)))
            .map_or(true, |unknown| unknown.is_some())
    }

    /// Whether an unreadable registered pack may hold `id` (its keys row
    /// does not exclude it): `false` on a sound catalog.
    pub(crate) fn may_hold_unreadably(&self, id: &StoreObjectId) -> CasResult<bool> {
        Ok(self.unknown_to(|| object_keys(id))?.is_some())
    }

    /// The registered packs that cannot be read, with their paths.
    pub(crate) fn unreadable_packs(&self, cas: &NativeCas) -> Vec<(PathBuf, CasError)> {
        self.damaged
            .iter()
            .map(|(seq, error)| {
                let path = self
                    .rows
                    .iter()
                    .find(|row| row.seq == *seq)
                    .map_or_else(|| cas.objects_dir.join(PACKS_DIR), |row| row.location(cas));
                (path, error.clone())
            })
            .collect()
    }
}

/// One pack's blocks as its audit reads them, through one handle (an inline
/// pack: from its image).
struct AuditedBlocks<'a> {
    loaded: &'a LoadedPack,
    file: CasResult<Option<PinnedFile>>,
    /// The last block read for the base of a delta in another block: the
    /// deltas of a base follow it.
    base: Option<(u32, Arc<Vec<u8>>)>,
}

impl<'a> AuditedBlocks<'a> {
    fn open(cas: &NativeCas, loaded: &'a LoadedPack) -> Self {
        let file = (!loaded.is_inline()).then(|| loaded.open(cas)).transpose();
        Self {
            loaded,
            file,
            base: None,
        }
    }

    fn read(&self, block: u32) -> CasResult<Vec<u8>> {
        let (path, index) = (&self.loaded.path, &self.loaded.index);
        let file = self.file.as_ref().map_err(Clone::clone)?;
        let source = match (file, &self.loaded.image) {
            (Some(file), _) => pack::PackSource::File(file.file()),
            (None, Some(image)) => pack::PackSource::Image(image),
            (None, None) => return Err(pack::pack_corruption(path, "pack not opened")),
        };
        pack::read_block_from(source, path, index, block)
    }

    fn read_base(&mut self, block: u32) -> CasResult<Arc<Vec<u8>>> {
        if let Some((_, raw)) = self.base.as_ref().filter(|(held, _)| *held == block) {
            return Ok(Arc::clone(raw));
        }
        let raw = Arc::new(self.read(block)?);
        self.base = Some((block, Arc::clone(&raw)));
        Ok(raw)
    }

    /// The body of `record`, unverified, from its decompressed block `raw`.
    fn body<'r>(&mut self, raw: &'r [u8], record: pack::RecordRef) -> CasResult<Cow<'r, [u8]>> {
        let loaded = self.loaded;
        match record {
            pack::RecordRef::Explicit(ordinal) => {
                loaded.explicit_body(raw, ordinal, |base| self.read_base(base))
            }
            pack::RecordRef::File(file) => {
                let location = loaded.index.files[file].location;
                pack::record_body(raw, location, FILE_KIND, &loaded.path).map(Cow::Borrowed)
            }
        }
    }

    /// The bytes `body` reads and rebuilds for `record` beside its own
    /// `block`: none unless it is a delta.
    fn rebuild_cost(&self, record: pack::RecordRef, block: u32) -> u64 {
        let index = &self.loaded.index;
        let base = match record {
            pack::RecordRef::Explicit(ordinal) => index.delta_base(ordinal),
            pack::RecordRef::File(_) => None,
        };
        let Some((_, _, base)) = base.and_then(|base| index.explicit(base)) else {
            return 0;
        };
        let held = self.base.as_ref().map(|(held, _)| *held);
        let read = if base.block == block || held == Some(base.block) {
            0
        } else {
            index.blocks[base.block as usize].raw_len
        };
        u64::from(read) + u64::from(base.length)
    }
}

/// How much a content record's binary `body` grows when decoded: 0 for any
/// other record, and for a body that does not walk.
fn content_expansion(loaded: &LoadedPack, record: pack::RecordRef, body: &[u8]) -> u64 {
    let pack::RecordRef::Explicit(ordinal) = record else {
        return 0;
    };
    let Some((code, digest, _)) = loaded.index.explicit(ordinal) else {
        return 0;
    };
    if pack::record_codec(code) != pack::CODEC_BINARY || pack::is_history_code(code) {
        return 0;
    }
    let own = pack::kind_of_code(code)
        .and_then(|kind| pack::object_id_of(kind, digest).ok())
        .map(|id| id.to_string());
    binary_expanded_len(code, own.as_deref(), body)
        .map_or(0, |expanded| expanded.saturating_sub(body.len() as u64))
}

/// (object id, display name, verification) of one pack record, from its body.
fn scrub_record(
    loaded: &LoadedPack,
    record: pack::RecordRef,
    body: CasResult<Cow<'_, [u8]>>,
    hash: Result<&(), &CasError>,
) -> (String, String, CasResult<()>) {
    match record {
        pack::RecordRef::Explicit(ordinal) => {
            let Some((kind, digest, _)) = loaded.index.explicit(ordinal) else {
                return (
                    "pack entry".into(),
                    "pack entry".into(),
                    Err(pack::pack_corruption(&loaded.path, "entry vanished")),
                );
            };
            // Its block was checked against its registered hash by the
            // caller; its id, key and canonical bytes are checked by fsck's
            // history projection.
            if pack::is_history_code(kind) {
                let name = format!("history:{}", pack::digest_text(digest));
                let checked = hash.map_err(Clone::clone).and(body.map(|_| ()));
                return (name.clone(), name, checked);
            }
            let Some(object_kind) = pack::kind_of_code(kind) else {
                return (
                    "pack entry".into(),
                    "pack entry".into(),
                    Err(pack::pack_corruption(&loaded.path, "unknown kind")),
                );
            };
            let id = match pack::object_id_of(object_kind, digest) {
                Ok(id) => id,
                Err(error) => return ("pack entry".into(), "pack entry".into(), Err(error)),
            };
            let checked = body.and_then(|body| validate_pack_record(&id, &body).map(|_| ()));
            (id.to_string(), id.to_string(), checked)
        }
        pack::RecordRef::File(file) => {
            let file_record = loaded.index.files[file];
            let name = pack::digest_text(&file_record.file_id);
            let chunk = StoreObjectId::ChunkRaw(
                ChunkId::parse(pack::digest_text(&file_record.chunk_id))
                    .unwrap_or_else(|_| unreachable!("a 32-byte digest is a ChunkId")),
            )
            .to_string();
            let checked = (|| {
                let body = body?;
                let (file_id, chunk_id) = loaded.alias_ids(file)?;
                validate_file_record_chunk(chunk_id, &body, file_record.recipe)?;
                if FileId::from_bytes(&body) != file_id {
                    return Err(pack::pack_corruption(
                        &loaded.path,
                        "file record bytes differ from its FileId",
                    ));
                }
                loaded.alias_manifest_digest(file).map(|_| ())
            })();
            (chunk, format!("file {name}"), checked)
        }
    }
}
