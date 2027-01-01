//! Resident File content for one planning call.
//!
//! A File in `MergeObjects.files` is verified against its FileId and charged to
//! `max_input_bytes` once, during closure validation.
//!
//! A lazy [`MergeFileSource`] instead proves presence without reading content
//! (for a local Store: the File is reachable from an admitted Tree, and durable
//! admission is closed by induction). Bytes are loaded only where planning
//! actually inspects content (multi-side content leaves, semantic payloads,
//! block resolution), verified against the FileId on every load, and charged to
//! the same input budget until what needed them is settled (`release`).
//! The Lens calls started ahead of the walk read theirs early (`read_ahead`),
//! within that budget; each File is charged when the walk reaches it.
//! `max_input_bytes` therefore bounds resident bytes, never unread closure Files.
//! Texts that were merged into one base stay until the end (`keep`).
use super::*;
use layrs_lens_text::is_text;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Of the Trees of the history: some 50 MiB.
const MAX_HELD_ENTRIES: usize = 1 << 17;

/// Lazily loaded immutable File content.
pub trait MergeFileSource {
    /// Presence claim made without reading content. Return true only when the
    /// exact File is durably available to [`MergeFileSource::load`], e.g.
    /// because it is reachable from a Tree admitted to the caller's Space.
    fn contains(&self, id: &FileId) -> bool;
    /// The length of that content, without reading it.
    fn length(&self, id: &FileId) -> std::result::Result<u64, String>;
    /// Exact content bytes. The planner re-derives and checks the FileId of
    /// every loaded value; a mismatch rejects the plan.
    fn load(&self, id: &FileId) -> std::result::Result<Vec<u8>, String>;
    /// A Step of the history of the heads, a Tree of one and a Conflict in it, that are not
    /// in the closure: a merge over several bases may ask for some. None if they are not
    /// there.
    fn step(&self, id: &StepId) -> std::result::Result<Option<Step>, String>;
    fn tree(&self, id: &TreeId) -> std::result::Result<Option<Tree>, String>;
    fn conflict(&self, id: &ConflictId) -> std::result::Result<Option<PlannedConflict>, String>;
}

/// Whether a block can have `bytes`.
pub(super) fn is_utf8_text(bytes: &[u8]) -> bool {
    is_text(bytes) && std::str::from_utf8(bytes).is_ok()
}

/// Borrowed in-memory bytes or a shared lazily loaded value.
pub enum FileBytes<'a> {
    Borrowed(&'a [u8]),
    Shared(Rc<Vec<u8>>),
}

impl std::ops::Deref for FileBytes<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Shared(bytes) => bytes.as_slice(),
        }
    }
}

/// The contents that a call reads, each verified once.
pub struct Files<'a> {
    memory: &'a BTreeMap<FileId, Vec<u8>>,
    source: Option<&'a dyn MergeFileSource>,
    loaded: RefCell<BTreeMap<FileId, Rc<Vec<u8>>>>,
    /// Verified content that planning has not asked for yet, not charged.
    early: RefCell<BTreeMap<FileId, Rc<Vec<u8>>>>,
    /// Texts that are only bases.
    kept: RefCell<BTreeMap<FileId, Rc<Vec<u8>>>>,
    /// In-memory Files already verified and charged.
    resident: RefCell<BTreeSet<FileId>>,
    /// Those that `text` proved to be texts.
    texts: RefCell<BTreeSet<FileId>>,
    /// The last that `tree` gave, and how many entries they have.
    trees: RefCell<(BTreeMap<TreeId, Rc<Tree>>, usize)>,
    bytes: Cell<usize>,
    limit: usize,
}

impl<'a> Files<'a> {
    /// Of `memory` and of `source`, up to `limit` bytes at once.
    pub fn new(
        memory: &'a BTreeMap<FileId, Vec<u8>>,
        source: Option<&'a dyn MergeFileSource>,
        limit: usize,
    ) -> Self {
        Self {
            memory,
            source,
            loaded: RefCell::new(BTreeMap::new()),
            early: RefCell::new(BTreeMap::new()),
            kept: RefCell::new(BTreeMap::new()),
            resident: RefCell::new(BTreeSet::new()),
            texts: RefCell::new(BTreeSet::new()),
            trees: RefCell::default(),
            bytes: Cell::new(0),
            limit,
        }
    }

    /// Charge resident input bytes (Steps, metadata, File content).
    pub(crate) fn charge(&self, bytes: usize) -> MergeResult<()> {
        let total = self
            .bytes
            .get()
            .checked_add(bytes)
            .ok_or(GraphMergeError::Limit("input bytes"))?;
        if total > self.limit {
            return Err(GraphMergeError::Limit("input bytes"));
        }
        self.bytes.set(total);
        Ok(())
    }

    /// Closure validation of a File entry. In-memory content is verified and
    /// charged; source-only content is proven present without being read.
    pub(crate) fn require(&self, id: &FileId, mismatch: &'static str) -> MergeResult<()> {
        if let Some(bytes) = self.memory.get(id) {
            return self.admit_memory(id, bytes, mismatch);
        }
        if self.loaded.borrow().contains_key(id) || self.source.is_some_and(|s| s.contains(id)) {
            return Ok(());
        }
        Err(GraphMergeError::Missing(id.to_string()))
    }

    fn admit_memory(&self, id: &FileId, bytes: &[u8], mismatch: &'static str) -> MergeResult<()> {
        if self.resident.borrow().contains(id) {
            return Ok(());
        }
        self.charge(bytes.len())?;
        if FileId::from_bytes(bytes) != *id {
            return Err(invalid(mismatch));
        }
        self.resident.borrow_mut().insert(id.clone());
        Ok(())
    }

    /// The length of content that `require` proved present.
    pub fn length(&self, id: &FileId) -> MergeResult<usize> {
        if let Some(bytes) = self.memory.get(id) {
            return Ok(bytes.len());
        }
        if let Some(bytes) = self.kept.borrow().get(id) {
            return Ok(bytes.len());
        }
        let source = self.source.filter(|source| source.contains(id));
        let source = source.ok_or_else(|| GraphMergeError::Missing(id.to_string()))?;
        let length = source.length(id).map_err(invalid)?;
        Ok(usize::try_from(length).unwrap_or(usize::MAX))
    }

    /// A Step of the history.
    pub(crate) fn step(&self, id: &StepId) -> MergeResult<Step> {
        self.of_history(id, |source| source.step(id))
    }

    /// A Conflict in one.
    pub(crate) fn conflict(&self, id: &ConflictId) -> MergeResult<PlannedConflict> {
        self.of_history(id, |source| source.conflict(id))
    }

    /// A Tree of one, unless it is `known`. A long history has more than what can be held.
    pub(crate) fn tree(&self, id: &TreeId, known: Option<&Tree>) -> MergeResult<Rc<Tree>> {
        if let Some(tree) = self.trees.borrow().0.get(id) {
            return Ok(tree.clone());
        }
        let tree = Rc::new(match known {
            Some(tree) => tree.clone(),
            None => self.of_history(id, |source| source.tree(id))?,
        });
        let (trees, held) = &mut *self.trees.borrow_mut();
        *held += tree.entries().len();
        if *held > MAX_HELD_ENTRIES {
            trees.clear();
            *held = tree.entries().len();
        }
        trees.insert(id.clone(), tree.clone());
        Ok(tree)
    }

    fn of_history<T>(
        &self,
        id: impl std::fmt::Display,
        read: impl Fn(&dyn MergeFileSource) -> std::result::Result<Option<T>, String>,
    ) -> MergeResult<T> {
        let found = self.source.map(read).transpose().map_err(invalid)?;
        let missing = || GraphMergeError::Missing(id.to_string());
        found.flatten().ok_or_else(missing)
    }

    /// How many bytes can be charged yet.
    pub(crate) fn room(&self) -> usize {
        self.limit - self.bytes.get()
    }

    /// Whether `get` can have all of `ids` at once.
    pub(crate) fn has_room_for<'i>(
        &self,
        ids: impl Iterator<Item = &'i FileId>,
    ) -> MergeResult<bool> {
        let mut left = self.room();
        for id in ids {
            let is_charged = self.resident.borrow().contains(id)
                || self.loaded.borrow().contains_key(id)
                || self.kept.borrow().contains_key(id);
            if !is_charged {
                let Some(rest) = left.checked_sub(self.length(id)?) else {
                    return Ok(false);
                };
                left = rest;
            }
        }
        Ok(true)
    }

    /// Adds a text that is only a base to what `get` answers, unless there is no room
    /// for it. The ID of one with an open conflict is that of no file.
    pub(crate) fn keep(&self, bytes: Vec<u8>) -> MergeResult<Option<FileId>> {
        let mut id = FileId::from_bytes(&bytes);
        if !is_text(&bytes) {
            let open = digest("layrs-open-base-v1", &json!(id))?;
            id = FileId::parse(open.as_str()).map_err(invalid)?;
        }
        if !self.is_kept(&id) {
            if self.charge(bytes.len()).is_err() {
                return Ok(None);
            }
            self.kept.borrow_mut().insert(id.clone(), Rc::new(bytes));
        }
        Ok(Some(id))
    }

    /// Whether only this merge has it.
    pub(crate) fn is_kept(&self, id: &FileId) -> bool {
        self.kept.borrow().contains_key(id)
    }

    /// Whether that is a text with an open conflict.
    pub(crate) fn is_open(&self, id: &FileId) -> bool {
        let kept = self.kept.borrow();
        kept.get(id).is_some_and(|bytes| !is_text(bytes))
    }

    /// Lets go of the loaded content, once the file or the Conflict that needed
    /// it is settled: few share theirs.
    pub(crate) fn release(&self) {
        let loaded = self.loaded.take();
        let bytes: usize = loaded.values().map(|bytes| bytes.len()).sum();
        self.bytes.set(self.bytes.get() - bytes);
    }

    /// Verified content, loaded from the source unless it still is.
    pub fn get(&self, id: &FileId, mismatch: &'static str) -> MergeResult<FileBytes<'a>> {
        if let Some(bytes) = self.memory.get(id) {
            self.admit_memory(id, bytes, mismatch)?;
            return Ok(FileBytes::Borrowed(bytes));
        }
        for known in [&self.kept, &self.loaded] {
            if let Some(bytes) = known.borrow().get(id) {
                return Ok(FileBytes::Shared(bytes.clone()));
            }
        }
        if let Some(bytes) = self.early.borrow_mut().remove(id) {
            self.charge(bytes.len())?;
            self.loaded.borrow_mut().insert(id.clone(), bytes.clone());
            return Ok(FileBytes::Shared(bytes));
        }
        let source = self
            .source
            .filter(|source| source.contains(id))
            .ok_or_else(|| GraphMergeError::Missing(id.to_string()))?;
        let bytes = source
            .load(id)
            .map_err(|error| invalid(format!("File {id} could not be loaded: {error}")))?;
        self.charge(bytes.len())?;
        if FileId::from_bytes(&bytes) != *id {
            return Err(invalid(mismatch));
        }
        let bytes = Rc::new(bytes);
        self.loaded.borrow_mut().insert(id.clone(), bytes.clone());
        Ok(FileBytes::Shared(bytes))
    }

    /// As `get`, after it lets go of the others if there is no room for all. None if there
    /// still is none.
    pub(crate) fn get_if_room(&self, id: &FileId) -> MergeResult<Option<FileBytes<'a>>> {
        let has_room = || self.has_room_for([id].into_iter());
        if !has_room()? {
            self.release();
            if !has_room()? {
                return Ok(None);
            }
        }
        self.get(id, "File content ID mismatch").map(Some)
    }

    /// The content of `id`, which has to be a UTF-8 text.
    pub fn text(&self, id: &FileId) -> MergeResult<FileBytes<'a>> {
        let bytes = self.get(id, "block file hash/text")?;
        if !self.texts.borrow().contains(id) {
            if !is_utf8_text(&bytes) {
                return Err(invalid("block file hash/text"));
            }
            self.texts.borrow_mut().insert(id.clone());
        }
        Ok(bytes)
    }

    /// Content that `get` will be asked for later, which charges it then. `None`
    /// if it cannot be loaded, is wrong or does not fit the budget with what is
    /// resident: `get` decides and reports.
    pub(crate) fn read_ahead(&self, id: &FileId) -> Option<FileBytes<'a>> {
        if self.memory.contains_key(id) || self.loaded.borrow().contains_key(id) {
            return self.get(id, "File content ID mismatch").ok();
        }
        let mut early = self.early.borrow_mut();
        if let Some(bytes) = early.get(id) {
            return Some(FileBytes::Shared(bytes.clone()));
        }
        let resident = early.values().map(|bytes| bytes.len()).sum::<usize>() + self.bytes.get();
        let bytes = self.source?.load(id).ok()?;
        if bytes.len() > self.limit.saturating_sub(resident) || FileId::from_bytes(&bytes) != *id {
            return None;
        }
        let bytes = Rc::new(bytes);
        early.insert(id.clone(), bytes.clone());
        Some(FileBytes::Shared(bytes))
    }
}
