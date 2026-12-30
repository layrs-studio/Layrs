//! Reads every registered copy once, at its own place, and notes what each
//! record says; nothing is judged across records before all are read.
use super::records::{Copies, Number, Records};
use super::references::Admissions;
use super::*;
use crate::scm_v1::cas::{
    Audited, CasResult, FILE_KIND, Identity, digest_text, identity_of, kind_code,
};
use crate::scm_v1::references::{Reference, label, object_references};
use FsckFindingCode::{
    CasCorruption, CasPackKeysMismatch, CrossSpaceReference, ForeignKeyViolation,
    ManifestReconstructionFailure,
};
use layrs_core::scm::{FileIdHasher, FileManifest, Tree};
use layrs_store::scm::{CanonicalObject, CanonicalProduct, StoreObjectKind};

/// The inspection of the records.
pub(super) struct RecordCheck<'c, 'a> {
    pub(super) context: &'c mut Context<'a>,
    pub(super) cas: NativeCas,
    pub(super) catalog: Arc<RegisteredCatalog>,
    pub(super) records: Records,
    /// The Files that Trees name. Their entries are counted, not kept: they
    /// outnumber every other reference.
    pub(super) files: BTreeMap<Number, NamedFile>,
    /// What each Space admits.
    pub(super) admissions: Admissions,
    /// The Files that the Trees each Space admits name.
    pub(super) named_files: Admissions,
    pub(super) history: history::History,
    /// The Space of each metadata row that a record names, or none for a
    /// missing row.
    rows: HashMap<Reference, Option<String>>,
}

pub(super) struct NamedFile {
    /// The first Tree read that names it.
    pub(super) tree: Number,
    /// How many Tree entries name it.
    pub(super) entries: u64,
}

impl<'c, 'a> RecordCheck<'c, 'a> {
    pub(super) fn new(
        context: &'c mut Context<'a>,
        cas: NativeCas,
        catalog: Arc<RegisteredCatalog>,
    ) -> Self {
        Self {
            context,
            cas,
            catalog,
            records: Records::default(),
            files: BTreeMap::new(),
            admissions: Admissions::default(),
            named_files: Admissions::default(),
            history: history::History::default(),
            rows: HashMap::new(),
        }
    }

    pub(super) fn check(mut self) -> Checked {
        self.check_keys_rows();
        // First, for each Tree to tell in which Spaces its Files are wanted.
        self.read_admissions()?;
        self.read_copies()?;
        self.note_damaged_manifests();
        self.records.seal();
        self.admissions.admit_files(&self.records);
        self.check_history_rows()?;
        self.check_names();
        self.check_files();
        let roots = self.check_naming_rows()?;
        self.check_ancestries()?;
        self.compute_reachability(roots)
    }

    /// Every keys row against its pack's index: a wrong one would turn a lost
    /// pack into a false "absent".
    fn check_keys_rows(&mut self) {
        let problems = self
            .catalog
            .keys_row_problems(self.context.connection, &self.cas);
        match problems {
            Ok(problems) => {
                for (path, problem) in problems {
                    self.finding(FsckFinding::new(CasPackKeysMismatch, problem).at(path));
                }
            }
            Err(error) => {
                let code = FsckFindingCode::of(&error, CasPackKeysMismatch);
                self.finding(FsckFinding::new(code, error.to_string()));
            }
        }
    }

    fn read_copies(&mut self) -> Checked {
        let (cas, catalog) = (self.cas.clone(), Arc::clone(&self.catalog));
        let mut result = Ok(());
        let mut visit = |path: &Path, audited: Audited| {
            if result.is_ok() {
                result = self.visit(path, audited);
            }
        };
        catalog.audit_packs(&cas, &mut visit);
        catalog.audit_loose(&cas, &mut visit);
        result
    }

    fn visit(&mut self, path: &Path, audited: Audited) -> Checked {
        self.report_damage(path, &audited);
        if !matches!(audited, Audited::Pack(_)) {
            self.context.report.checked_objects += 1;
        }
        match audited {
            Audited::Pack(_) => {}
            Audited::Object {
                code,
                digest,
                result,
            } => self.visit_object((code, digest), result)?,
            Audited::File {
                file,
                chunk,
                manifest,
                result,
            } => self.visit_file(file, chunk, manifest, result.is_ok()),
            Audited::History {
                code,
                key,
                sequence,
                space,
                result,
            } => {
                let body = result.ok();
                self.visit_history((code, key), sequence, space.as_deref(), body.as_deref())?;
            }
        }
        Ok(())
    }

    /// Reports a damaged copy at its place, even when a sound one serves every
    /// read.
    fn report_damage(&mut self, path: &Path, audited: &Audited) {
        let Some((name, error)) = audited.failure() else {
            return;
        };
        let code = FsckFindingCode::of(error, CasCorruption);
        let finding = FsckFinding::new(code, format!("{name}{}: {error}", error.code())).at(path);
        self.finding(match audited {
            Audited::Pack(_) => finding,
            Audited::Object { digest, .. } => finding.object(digest_text(digest)),
            Audited::File { chunk, .. } => finding.object(digest_text(chunk)),
            Audited::History { key, .. } => finding.entity(digest_text(key)),
        });
    }

    fn visit_object(
        &mut self,
        identity: Identity,
        result: CasResult<Option<CanonicalObject>>,
    ) -> Checked {
        let number = self.records.number(identity);
        let Ok(object) = result else {
            self.records.mark_damaged(number);
            return Ok(());
        };
        if !self.records.mark_sound(number) {
            return Ok(());
        }
        let Some(object) = object else {
            return Ok(());
        };
        if let CanonicalObject::RepositoryView(view) = &object {
            self.records.set_owner(number, view.space_id().as_str());
            self.note_heads(number, view);
        }
        let references = match object_references(&object) {
            Ok(references) => references,
            Err(error) => {
                let finding = FsckFinding::new(CasCorruption, error.to_string());
                self.finding(finding.object(digest_text(&identity.1)));
                return Ok(());
            }
        };
        for reference in references {
            self.add_reference(number, reference)?;
        }
        match object {
            CanonicalObject::Tree(tree) => self.count_files(number, &tree),
            CanonicalObject::FileManifest(manifest) => self.visit_manifest(number, &manifest),
            CanonicalObject::Product(product) => self.check_product(&product)?,
            _ => {}
        }
        Ok(())
    }

    /// Notes that `source` names a record, or checks the metadata row it names.
    pub(super) fn add_reference(&mut self, source: Number, reference: Reference) -> Checked {
        let target = match &reference {
            Reference::Record(id) => self.records.number(identity_of(id).map_err(native)?),
            Reference::File(id) => self.records.number((FILE_KIND, id.digest_bytes())),
            Reference::Origin(id) => self.object(StoreObjectKind::Step, id.digest_bytes()),
            Reference::History(code, id) => self.records.history_number(*code, id),
            Reference::Row(table, column, id) => {
                let space = match self.rows.get(&reference) {
                    Some(space) => space.clone(),
                    None => {
                        let space = row_space(self.context.connection, table, column, id)?;
                        self.rows.insert(reference.clone(), space.clone());
                        space
                    }
                };
                self.check_row_space(source, label(&reference), id, space.as_deref());
                return Ok(());
            }
        };
        self.records.add_name(source, target);
        Ok(())
    }

    fn check_row_space(&mut self, source: Number, kind: &str, id: &str, space: Option<&str>) {
        let owner = self.records.owner(source);
        let owner = owner.map(|owner| self.records.spaces()[owner].as_str());
        let (code, problem) = match space {
            None => (ForeignKeyViolation, "which is missing"),
            Some(_) if owner.is_none() || space == owner => return,
            Some(_) => (CrossSpaceReference, "of another Space"),
        };
        let message = format!("names {kind} {id}, {problem}");
        let source = self.records.id(source);
        self.finding(FsckFinding::new(code, message).entity(source));
    }

    fn count_files(&mut self, tree: Number, value: &Tree) {
        let spaces = self.admissions.spaces_of(tree);
        for file in value
            .entries()
            .iter()
            .filter_map(|entry| entry.target().file_id())
        {
            let file = self.records.number((FILE_KIND, file.digest_bytes()));
            let named = NamedFile { tree, entries: 0 };
            self.files.entry(file).or_insert(named).entries += 1;
            for space in &spaces {
                self.named_files.insert(*space, file);
            }
        }
    }

    /// A file record holds a File, its one chunk and the manifest that rebuilds
    /// it.
    fn visit_file(
        &mut self,
        file: [u8; 32],
        chunk: [u8; 32],
        manifest: Option<[u8; 32]>,
        sound: bool,
    ) {
        let file = self.records.number((FILE_KIND, file));
        let chunk = self.object(StoreObjectKind::ChunkRaw, chunk);
        let manifest =
            manifest.map(|manifest| self.object(StoreObjectKind::FileManifest, manifest));
        for number in [Some(file), Some(chunk), manifest].into_iter().flatten() {
            if sound {
                self.records.mark_sound(number);
            } else {
                self.records.mark_damaged(number);
            }
        }
        if let Some(manifest) = manifest {
            self.records.add_name(file, manifest);
            self.records.add_name(manifest, chunk);
        }
    }

    /// A manifest that cannot be read is still one of its File, as its index
    /// lists it: the File is damaged with it, neither missing nor unadmitted.
    fn note_damaged_manifests(&mut self) {
        let catalog = Arc::clone(&self.catalog);
        for (file, manifest) in catalog.listed_manifests() {
            let manifest = self.object(StoreObjectKind::FileManifest, manifest);
            if self.records.copies(manifest) == Copies::Damaged {
                let file = self.records.number((FILE_KIND, file));
                self.records.mark_damaged(file);
                self.records.add_name(file, manifest);
            }
        }
    }

    fn object(&mut self, kind: StoreObjectKind, digest: [u8; 32]) -> Number {
        self.records.number((kind_code(kind), digest))
    }

    /// A manifest rebuilds its File from its chunks, and its pack lists it for
    /// that File, with its length.
    fn visit_manifest(&mut self, number: Number, manifest: &FileManifest) {
        let file = manifest.file_id().digest_bytes();
        let node = self.records.number((FILE_KIND, file));
        self.records.mark_sound(node);
        self.records.add_name(node, number);
        for entry in manifest.chunks() {
            let chunk = entry.chunk_id().digest_bytes();
            let chunk = self.object(StoreObjectKind::ChunkRaw, chunk);
            self.records.add_name(number, chunk);
        }
        let id = manifest.id().as_str();
        if let Err(finding) = self.rebuild(manifest) {
            self.finding(finding.object(id));
        }
        match self.catalog.file_manifests(manifest.file_id()) {
            Ok(listed) => {
                let same = |length: u64| length == manifest.byte_length();
                if !listed
                    .iter()
                    .any(|entry| &entry.id == manifest.id() && same(entry.file_length))
                {
                    self.context.projection_divergence(
                        "pack FileId section",
                        id,
                        "does not list the manifest with its File's length",
                    );
                }
            }
            // Unknown beside an unreadable pack that may list the File too.
            Err(_) if self.catalog.may_hold_unreadably(FILE_KIND, &file) => {}
            Err(error) => {
                let code = FsckFindingCode::of(&error, CasCorruption);
                let message = format!("{}: {error}", error.code());
                self.finding(FsckFinding::new(code, message).object(id));
            }
        }
    }

    /// Streams the chunks of `manifest`, each verified, through its File's hash.
    fn rebuild(&self, manifest: &FileManifest) -> Result<(), FsckFinding> {
        let failure = |message| FsckFinding::new(ManifestReconstructionFailure, message);
        let mut hasher = FileIdHasher::new();
        let mut length = 0_u64;
        for entry in manifest.chunks() {
            let chunk = entry.chunk_id();
            // A whole manifest's chunk is a whole record, any other manifest's
            // never is: the stream verifies the copy as that record's.
            if self.catalog.whole_record(chunk) != manifest.chunks_are_whole() {
                return Err(failure(format!(
                    "Chunk {chunk} is not named in its manifest's domain"
                )));
            }
            let streamed = self
                .cas
                .stream_verified_chunk(chunk, |part| hasher.update(part))
                .map_err(|error| {
                    let code = FsckFindingCode::of(&error, ManifestReconstructionFailure);
                    FsckFinding::new(code, error.to_string())
                })?;
            if streamed != entry.byte_length() {
                return Err(failure(format!(
                    "Chunk {chunk} length is {streamed}, expected {}",
                    entry.byte_length()
                )));
            }
            length += streamed;
        }
        if length != manifest.byte_length() {
            return Err(failure(format!(
                "reconstructed length is {length}, expected {}",
                manifest.byte_length()
            )));
        }
        let actual = hasher.finish();
        if &actual != manifest.file_id() {
            return Err(failure(format!(
                "reconstructed FileId is {actual}, expected {}",
                manifest.file_id()
            )));
        }
        Ok(())
    }

    fn check_product(&mut self, product: &CanonicalProduct) -> Checked {
        let id = product.id().as_str();
        let logical_id: Option<String> = self
            .context
            .connection
            .prepare_cached("SELECT product_id FROM products WHERE product_object_id=?1")?
            .query_row([id], |row| row.get(0))
            .optional()?;
        if logical_id.as_deref() != Some(product.envelope().logical_id()) {
            self.context.projection_divergence(
                "products",
                id,
                "logical ID differs from canonical Product",
            );
        }
        Ok(())
    }

    /// Whether an unreadable pack may hold the record, or its admissions: what
    /// is not found of it is then unknown, not missing (the pack is reported).
    pub(super) fn may_be_unreadable(&self, number: Number) -> bool {
        let (code, digest) = self.records.identity(number);
        self.catalog.may_hold_unreadably(code, &digest)
    }

    /// Whether no copy of the record is registered, in a readable pack or not.
    pub(super) fn is_missing(&self, number: Number) -> bool {
        self.records.copies(number) == Copies::None && !self.may_be_unreadable(number)
    }

    pub(super) fn finding(&mut self, finding: FsckFinding) {
        self.context.finding(finding);
    }
}

/// The Space of a metadata row (of a Space's own row: itself), if it exists.
fn row_space(
    connection: &Connection,
    table: &str,
    column: &str,
    id: &str,
) -> rusqlite::Result<Option<String>> {
    connection
        .prepare_cached(&format!("SELECT space_id FROM {table} WHERE {column}=?1"))?
        .query_row([id], |row| row.get(0))
        .optional()
}

pub(super) fn native(error: impl fmt::Display) -> FsckError {
    FsckError::Native(error.to_string())
}
