//! Checks every registered copy at its own place, for scrub and fsck.
use super::keys::{PackKeys, keys_of};
use super::pack::{self, FILE_KIND};
use super::*;
use layrs_core::scm::FileId;
use rusqlite::Connection;
use std::borrow::Cow;

impl LoadedPack {
    /// The keys row this pack's index gives: what its builder wrote when it
    /// sealed it, each file record's alias manifest rebuilt and hashed.
    fn rebuild_keys(&self) -> CasResult<PackKeys> {
        let index = &self.index;
        let explicit = (0..index.explicit_count())
            .filter_map(|ordinal| index.explicit(ordinal).map(|(code, id, _)| (code, id)));
        let manifests: Vec<[u8; 32]> = (0..index.files.len())
            .map(|file| self.alias_manifest_digest(file))
            .collect::<CasResult<_>>()?;
        let section = index.fileid_section.iter().map(|entry| &entry.file_id);
        let keys = keys_of(
            explicit,
            &index.spaces,
            index.files.iter().zip(&manifests),
            section,
        );
        PackKeys::build(keys, &index.digest)
            .map_err(|error| pack::pack_corruption(&self.path, error.to_string()))
    }
}

/// What an audit read, verified at its own place.
#[derive(Debug)]
pub(crate) enum Audited {
    /// A registered pack that cannot be read: its records are unnamed.
    Pack(CasError),
    /// A block that fails its registered hash. Its history records fail with
    /// it; its content records are judged by their ids.
    Block(u32, CasError),
    /// A copy of an object: the object, or none for a chunk, which is hashed
    /// and dropped.
    Object {
        code: u8,
        digest: [u8; 32],
        result: CasResult<Option<CanonicalObject>>,
    },
    /// A file record: the File, its one chunk, and the manifest it stands for
    /// unless that does not rebuild.
    File {
        file: [u8; 32],
        chunk: [u8; 32],
        manifest: Option<[u8; 32]>,
        result: CasResult<()>,
    },
    /// A history record, in its canonical form.
    History {
        code: u8,
        key: [u8; 32],
        sequence: u64,
        space: Option<String>,
        result: CasResult<Vec<u8>>,
    },
}

impl Audited {
    /// The error of what failed, and the name a message gives it.
    pub(crate) fn failure(&self) -> Option<(String, &CasError)> {
        let digest = pack::digest_text;
        match self {
            Self::Pack(error) | Self::Block(_, error) => Some((String::new(), error)),
            Self::Object {
                digest: id, result, ..
            } => result
                .as_ref()
                .err()
                .map(|error| (format!("{}: ", digest(id)), error)),
            Self::File { file, result, .. } => result
                .as_ref()
                .err()
                .map(|error| (format!("file {}: ", digest(file)), error)),
            Self::History { key, result, .. } => result
                .as_ref()
                .err()
                .map(|error| (format!("history:{}: ", digest(key)), error)),
        }
    }
}

impl NativeCas {
    /// Scrub of the registered packs (loose files are walked by `scrub`
    /// itself).
    pub(super) fn scrub_registered(
        &self,
        catalog: &RegisteredCatalog,
        report: &mut CasScrubReport,
    ) {
        catalog.audit_packs(self, |path, audited| {
            if !matches!(audited, Audited::Block(..)) {
                report.checked_objects += 1;
            }
            if let Some((name, error)) = audited.failure() {
                report.issues.push(CasScrubIssue {
                    path: path.to_path_buf(),
                    code: error.code(),
                    message: format!("{name}{error}"),
                });
            }
        });
    }
}

impl RegisteredCatalog {
    /// Verifies every copy of the registered packs at its own place, never
    /// through the lookup by id (a sound copy elsewhere cannot hide a damaged
    /// one), from the metadata on disk now (never the process cache): each
    /// pack's index against its registered digest and entry count, then every
    /// block decompressed and every record verified, one block held at a time.
    /// Unreadable packs come first, so that a report cut short names them.
    /// Unregistered pack files are not present and are not checked.
    pub(crate) fn audit_packs(&self, cas: &NativeCas, mut visit: impl FnMut(&Path, Audited)) {
        let mut readable = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            match self.audited_pack(cas, row) {
                Ok(loaded) => readable.push(loaded),
                Err(error) => visit(&row.location(cas), Audited::Pack(error)),
            }
        }
        for loaded in readable {
            audit_pack(cas, &loaded, &mut visit);
        }
    }

    /// An audit catalog already holds a pack's fresh index (or why it is
    /// unreadable); any other catalog is reread now.
    fn audited_pack(&self, cas: &NativeCas, row: &RegisteredRow) -> CasResult<Arc<LoadedPack>> {
        if !self.fresh {
            let loaded = row.load(cas, &PacksDirectory::default(), true)?;
            check_registration(&loaded, &row.name, &row.digest, row.entries)?;
            return Ok(loaded);
        }
        if let Some(registered) = self.packs.iter().find(|pack| pack.seq == row.seq) {
            return Ok(Arc::clone(&registered.pack));
        }
        let known = self.damaged.iter().find(|(seq, _)| *seq == row.seq);
        Err(known.map_or_else(
            || pack::pack_corruption(&row.location(cas), "registered pack is unreadable"),
            |(_, error)| error.clone(),
        ))
    }

    /// Verifies every registered loose object at its own place.
    pub(crate) fn audit_loose(&self, cas: &NativeCas, mut visit: impl FnMut(&Path, Audited)) {
        for (digest, entry) in &self.loose {
            let named = pack::kind_of_code(entry.kind)
                .ok_or_else(|| pack::pack_corruption(&self_path(), "loose object kind"))
                .and_then(|kind| pack::object_id_of(kind, digest))
                .and_then(|id| Ok((cas.object_path(&id)?, id)));
            let (path, result) = match named {
                Ok((path, id)) => (path, read_loose_copy(cas, &id, entry.byte_length)),
                Err(error) => (self_path(), Err(error)),
            };
            visit(
                &path,
                Audited::Object {
                    code: entry.kind,
                    digest: *digest,
                    result,
                },
            );
        }
    }

    /// Each registered pack whose keys row is missing, damaged, another pack's
    /// or not what its index gives, with why. The row of an unreadable pack
    /// must check by itself: without it, every negative answer about the Store
    /// is unknown.
    pub(crate) fn keys_row_problems(
        &self,
        connection: &Connection,
        cas: &NativeCas,
    ) -> CasResult<Vec<(PathBuf, String)>> {
        let mut problems = Vec::new();
        for registered in &self.packs {
            let pack = &registered.pack;
            let stored = PackKeys::read(connection, registered.seq, &pack.index.digest)
                .map_err(sql_error)?;
            let problem = match stored {
                None => "registered pack has no keys row".to_owned(),
                Some(Err(error)) => error.to_string(),
                Some(Ok(stored)) => match pack.rebuild_keys() {
                    Ok(rebuilt) if rebuilt == stored => continue,
                    Ok(_) => "keys row differs from the pack's index".to_owned(),
                    Err(error) => error.to_string(),
                },
            };
            problems.push((pack.path.clone(), problem));
        }
        let unfiltered = self
            .damaged
            .iter()
            .filter(|(seq, _)| !self.damaged_filters.contains_key(seq));
        for (seq, _) in unfiltered {
            problems.push((
                self.registered_path(cas, *seq),
                "unreadable pack has no usable keys row: no absence can be proven beside it"
                    .to_owned(),
            ));
        }
        Ok(problems)
    }

    /// Whether an unreadable registered pack may hold the record of `code` and
    /// `digest`, or for `FILE_KIND` a manifest of that File: its keys row does
    /// not exclude it. `false` on a sound catalog.
    pub(crate) fn may_hold_unreadably(&self, code: u8, digest: &[u8; 32]) -> bool {
        let keys = || match pack::kind_of_code(code) {
            Some(kind) => object_keys(&pack::object_id_of(kind, digest)?),
            None if code == FILE_KIND => Ok(file_keys(&FileId::from_digest_bytes(digest))),
            None => Ok(vec![super::keys::explicit_key(code, digest)]),
        };
        self.unknown_to(keys)
            .map_or(true, |unknown| unknown.is_some())
    }

    /// Where the registered pack `seq` is.
    fn registered_path(&self, cas: &NativeCas, seq: i64) -> PathBuf {
        self.rows
            .iter()
            .find(|row| row.seq == seq)
            .map_or_else(|| cas.objects_dir.join(PACKS_DIR), |row| row.location(cas))
    }
}

/// A registered loose object, of the `length` its row gives; a chunk is
/// streamed and hashed, never held whole.
fn read_loose_copy(
    cas: &NativeCas,
    id: &StoreObjectId,
    length: u64,
) -> CasResult<Option<CanonicalObject>> {
    let read = match id {
        StoreObjectId::ChunkRaw(_) => cas
            .stream_loose_chunk(id, &mut |_| {})
            .map(|length| (length, None)),
        _ => cas
            .read_loose(id)
            .and_then(|object| Ok((encode_object(&object)?.len() as u64, Some(object)))),
    };
    let (actual, object) = read.map_err(|error| match error {
        CasError::NotFound { .. } => corruption(id, "registered loose object is missing"),
        other => other,
    })?;
    if actual != length {
        return Err(corruption(id, "loose object length differs from its row"));
    }
    Ok(object)
}

fn audit_pack(cas: &NativeCas, loaded: &LoadedPack, visit: &mut impl FnMut(&Path, Audited)) {
    let path = &loaded.path;
    let mut blocks = AuditedBlocks::open(cas, loaded);
    for (block, records) in loaded.index.records_by_block().into_iter().enumerate() {
        let block = block as u32;
        let raw = blocks.read(block);
        let hash = match &raw {
            Ok(raw) => pack::check_block_hash(&loaded.index, block, raw, path),
            Err(_) => Ok(()),
        };
        if let Err(error) = &hash {
            visit(path, Audited::Block(block, error.clone()));
        }
        for record in records {
            let body = raw
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|raw| blocks.body(raw, record));
            visit(path, audit_record(loaded, record, body, &hash));
        }
    }
}

/// One pack record verified, from its body and whether its block has its
/// registered `hash`.
fn audit_record(
    loaded: &LoadedPack,
    record: pack::RecordRef,
    body: CasResult<Cow<'_, [u8]>>,
    hash: &CasResult<()>,
) -> Audited {
    let ordinal = match record {
        pack::RecordRef::Explicit(ordinal) => ordinal,
        pack::RecordRef::File(file) => return audit_file(loaded, file, body),
    };
    let (code, digest) = match loaded.explicit(ordinal) {
        Ok((code, digest, _)) => (code, *digest),
        Err(error) => return Audited::Pack(error),
    };
    if let Some(entry) = loaded.index.history_entry(ordinal) {
        return Audited::History {
            code,
            key: digest,
            sequence: entry.sequence,
            space: loaded.index.space_of(entry).map(str::to_owned),
            result: hash
                .clone()
                .and(body)
                .and_then(|body| history_canonical(&body, &loaded.path)),
        };
    }
    let result = body.and_then(|body| {
        let kind = pack::kind_of_code(code)
            .ok_or_else(|| pack::pack_corruption(&loaded.path, "unknown record kind"))?;
        let object = validate_pack_record(&pack::object_id_of(kind, &digest)?, &body)?;
        Ok(Some(object).filter(|object| !matches!(object, CanonicalObject::ChunkRaw(_))))
    });
    Audited::Object {
        code,
        digest,
        result,
    }
}

fn audit_file(loaded: &LoadedPack, file: usize, body: CasResult<Cow<'_, [u8]>>) -> Audited {
    let record = loaded.index.files[file];
    let manifest = loaded.alias_manifest_digest(file);
    let result = body.and_then(|body| {
        let (file_id, chunk_id) = loaded.alias_ids(file)?;
        validate_file_record_chunk(chunk_id, &body, record.recipe)?;
        if FileId::from_bytes(&body) != file_id {
            return Err(pack::pack_corruption(
                &loaded.path,
                "file record bytes differ from its FileId",
            ));
        }
        manifest.clone().map(|_| ())
    });
    Audited::File {
        file: record.file_id,
        chunk: record.chunk_id,
        manifest: manifest.ok(),
        result,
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
}
