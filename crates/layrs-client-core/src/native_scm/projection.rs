//! Verified local checkout descriptors without materializing every file in RAM.
use super::*;
use layrs_core::scm::{FileId, SpaceId, StepId, Tree, TreeEntryTarget, TreeId};
use layrs_store::scm::{ScmReader, StoreObjectId};
use layrs_store_local::scm_v1::checkout::{
    projection_tree_id, CheckoutProjectionContent, CheckoutProjectionEntry,
};
use layrs_store_local::scm_v1::NativeScmReader;
use layrs_weave::graph_merge::InstallationBundle;
use std::collections::{BTreeMap, BTreeSet};

impl NativeWorkspace {
    /// The Step must be admitted to this Space. Paths, kinds and sizes come
    /// from validated metadata (Trees, FileManifests); file bytes are NOT
    /// re-read here. Anything that writes or publishes bytes verifies them at
    /// use; `verify_changed_content` front-loads that check for a transition.
    pub fn read_step_projection(&self, step: &StepId) -> Result<Vec<CheckoutProjectionEntry>> {
        let store = self.open_store()?;
        let state = self.state_with(&store)?;
        self.read_step_projection_with(&store, state.space.id(), step)
    }

    /// `read_step_projection` in a known `space`, for a projection read once (a
    /// transition's base and target): not kept in this process's memo, whose
    /// copy of every entry costs more than it saves there.
    pub(super) fn read_step_projection_once_in(
        &self,
        space: &SpaceId,
        step: &StepId,
    ) -> Result<Vec<CheckoutProjectionEntry>> {
        if let Some(cached) = self.memoized_projection(space, step) {
            return Ok(cached);
        }
        let store = self.session_store()?;
        self.read_step_projection_once_with(&store, space, step)
    }

    /// `read_step_projection_with`, not kept in the memo (see
    /// `read_step_projection_once_in`).
    pub(super) fn read_step_projection_once_with(
        &self,
        store: &layrs_store_local::scm_v1::NativeStoreOpen,
        space: &SpaceId,
        step: &StepId,
    ) -> Result<Vec<CheckoutProjectionEntry>> {
        if let Some(cached) = self.memoized_projection(space, step) {
            return Ok(cached);
        }
        let reader = NativeScmReader::new(store)?;
        read_admitted_step_projection(&reader, space, step, Some(store.layout().root()))
    }

    fn memoized_projection(
        &self,
        space: &SpaceId,
        step: &StepId,
    ) -> Option<Vec<CheckoutProjectionEntry>> {
        let key = (
            self.store_identity().to_owned(),
            self.metadata_identity().to_owned(),
            space.clone(),
            step.clone(),
        );
        projection_cache().lock().ok().and_then(|cache| {
            cache
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.as_ref().clone())
        })
    }

    /// Supplies a change index's bound projection (council s3, D1): the
    /// caller's `base` projection when it is the bound one, else the bound
    /// Tree's from the projection cache, else rebuilt from the Store's Trees.
    /// A cache file is replaced only when the rebuilt projection differs from
    /// it: a digest mismatch alone may be the index's (council s5 r1). Never
    /// re-hashes a file; entries it cannot resolve stay untrusted, so their
    /// files are read. Returns whether the index is bound to `base`.
    pub(super) fn resolve_change_index(
        &self,
        store: Option<&layrs_store_local::scm_v1::NativeStoreOpen>,
        index: &mut layrs_store_local::scm_v1::change_index::ChangeIndex,
        base: &[CheckoutProjectionEntry],
        known_refs: Option<&dyn layrs_store_local::scm_v1::projection_cache::FileRefs>,
    ) -> bool {
        use layrs_store_local::scm_v1::{change_index, projection_cache};
        let digest = change_index::projection_digest(base);
        if index.resolve_digested(base, &digest) {
            return true;
        }
        if !index.has_unresolved() {
            return false;
        }
        let Some(tree) = index.bound_tree().cloned() else {
            return false;
        };
        let opened;
        let store = match store {
            Some(store) => store,
            None => match self.open_store() {
                Ok(store) => {
                    opened = store;
                    &opened
                }
                Err(_) => return false,
            },
        };
        let Ok(reader) = NativeScmReader::new(store) else {
            return false;
        };
        // Only a Tree admitted to this Worktree's Space vouches for its
        // files' content: an index bound to a capture whose acceptance then
        // failed (recorded while it was accepted) names content the Store
        // never received, and its projection may be cached all the same
        // (council s23 review r3). Its entries stay untrusted: those files
        // are read again.
        let admitted = reader
            .get_worktree(self.worktree_id())
            .ok()
            .flatten()
            .and_then(|worktree| {
                reader
                    .object_admitted_to_space(
                        &StoreObjectId::Tree(tree.clone()),
                        worktree.space_id(),
                    )
                    .ok()
            })
            .unwrap_or(false);
        if !admitted {
            layrs_store_local::perf::count("change_index.bound_tree_not_admitted", 1);
            return false;
        }
        // The cached projection names most files by their pack records:
        // reading it needs the Store's catalog, which a caller may hold.
        if let Some(refs) = known_refs {
            let cached = projection_cache::load(self.store_root(), &tree, Some(refs));
            if cached.as_ref().is_some_and(|cached| index.resolve(cached)) {
                return false;
            }
        }
        let refs = reader.file_record_refs().ok().flatten();
        let refs = refs
            .as_ref()
            .map(|refs| refs as &dyn projection_cache::FileRefs);
        let cached = projection_cache::load(self.store_root(), &tree, refs);
        if cached.as_ref().is_some_and(|cached| index.resolve(cached)) {
            return false;
        }
        let _span = layrs_store_local::perf::span("change_index.rebuild_projection");
        let Ok(projection) = project_tree(&reader, &tree) else {
            return false;
        };
        index.resolve(&projection);
        if cached.as_ref() != Some(&projection) {
            match projection_tree_id(&projection) {
                // A wrong value is replaced in one write (council s12 r1).
                Ok(projection_tree) if cached.is_some() => projection_cache::replace(
                    self.store_root(),
                    &tree,
                    &projection_tree,
                    &projection,
                    refs,
                ),
                Ok(projection_tree) => projection_cache::save(
                    self.store_root(),
                    &tree,
                    &projection_tree,
                    &projection,
                    refs,
                ),
                Err(_) if cached.is_some() => projection_cache::remove(self.store_root(), &tree),
                Err(_) => {}
            }
        }
        false
    }

    /// `read_step_projection` on an already open Store, in `space`.
    pub(super) fn read_step_projection_with(
        &self,
        store: &layrs_store_local::scm_v1::NativeStoreOpen,
        space: &SpaceId,
        step: &StepId,
    ) -> Result<Vec<CheckoutProjectionEntry>> {
        // A Step and its Trees are immutable, a Space admission and a
        // `present` file availability are never withdrawn (no deletion of
        // admissions or CAS objects), so an admitted Step's projection is the
        // same for the life of the process: one transition reads the same
        // base and target several times.
        if let Some(cached) = self.memoized_projection(space, step) {
            return Ok(cached);
        }
        let reader = NativeScmReader::new(store)?;
        let projection =
            read_admitted_step_projection(&reader, space, step, Some(store.layout().root()))?;
        self.memoize_projection(space, step, projection.clone());
        Ok(projection)
    }

    /// Keeps the projection of an admitted Step for this process's next
    /// reads of it.
    pub(super) fn memoize_projection(
        &self,
        space: &SpaceId,
        step: &StepId,
        projection: Vec<CheckoutProjectionEntry>,
    ) {
        let key = (
            self.store_identity().to_owned(),
            self.metadata_identity().to_owned(),
            space.clone(),
            step.clone(),
        );
        if let Ok(mut cache) = projection_cache().lock() {
            if cache.iter().any(|(known, _)| *known == key) {
                return;
            }
            if cache.len() >= 4 {
                cache.remove(0);
            }
            cache.push((key, std::sync::Arc::new(projection)));
        }
    }

    /// Full content verification of exactly the files a transition from
    /// `before` to `after` will write or displace, before any journal,
    /// registration, capture or staging: a missing or corrupt target, or a
    /// base file whose Store copy is damaged, refuses cleanly in O(changed).
    /// Files in `provided` come from the transition's own new objects (e.g. a
    /// rewrite's created Step); the batch supplies and admission verifies them.
    pub(super) fn verify_changed_content(
        &self,
        before: &[CheckoutProjectionEntry],
        after: &[CheckoutProjectionEntry],
        provided: &BTreeSet<FileId>,
    ) -> Result<()> {
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        verify_changed_content(&reader, before, after, provided, true)
    }

    /// Base side only: the Store copy of every file a transition moves to
    /// backups or replaces must be intact before the journal, otherwise the
    /// backup would become its only copy. Target bytes need no pre-read: the
    /// materializer proves every staged byte, and a staging failure closes
    /// the untouched journal without touching the checkout.
    pub(super) fn verify_displaced_content(
        &self,
        before: &[CheckoutProjectionEntry],
        after: &[CheckoutProjectionEntry],
    ) -> Result<()> {
        let store = self.session_store()?;
        let reader = NativeScmReader::new(&store)?;
        verify_changed_content(&reader, before, after, &BTreeSet::new(), false)
    }
}

pub(super) fn verify_changed_content(
    reader: &NativeScmReader<'_>,
    before: &[CheckoutProjectionEntry],
    after: &[CheckoutProjectionEntry],
    provided: &BTreeSet<FileId>,
    target_side: bool,
) -> Result<()> {
    let _span = layrs_store_local::perf::span("transition.verify_changed_content");
    // Target side: the bytes this transition writes. Base side: the Store copy
    // of every file the transition moves to backups or replaces must be intact
    // too, otherwise the backup would become its only copy. Both projections
    // are sorted by path: one merge walk finds the entries that differ.
    debug_assert!(before.is_sorted_by(|x, y| x.path < y.path));
    debug_assert!(after.is_sorted_by(|x, y| x.path < y.path));
    let mut changed: Vec<&CheckoutProjectionEntry> = Vec::new();
    let (mut old, mut new) = (before.iter().peekable(), after.iter().peekable());
    loop {
        match (old.peek(), new.peek()) {
            (None, None) => break,
            (Some(prior), None) => {
                changed.push(prior);
                old.next();
            }
            (None, Some(next)) => {
                if target_side {
                    changed.push(next);
                }
                new.next();
            }
            (Some(prior), Some(next)) => match prior.path.cmp(&next.path) {
                std::cmp::Ordering::Less => {
                    changed.push(prior);
                    old.next();
                }
                std::cmp::Ordering::Greater => {
                    if target_side {
                        changed.push(next);
                    }
                    new.next();
                }
                std::cmp::Ordering::Equal => {
                    if prior.content != next.content {
                        if target_side {
                            changed.push(next);
                        }
                        changed.push(prior);
                    }
                    old.next();
                    new.next();
                }
            },
        }
    }
    let mut verified = BTreeSet::new();
    for entry in changed {
        if let CheckoutProjectionContent::File { file_id, .. } = &entry.content {
            if !provided.contains(file_id) && verified.insert(file_id.clone()) {
                let layrs_store::scm::FileAvailability::Present(_) = reader
                    .file_availability_with_budget(
                        file_id,
                        (1 << 24) + 2_048,
                        usize::MAX,
                        128,
                        1 << 24,
                    )?
                else {
                    return Err(NativeClientError::Missing("File"));
                };
            }
        }
    }
    Ok(())
}

const UNREPRESENTABLE: &str = "result Tree cannot be represented by a checkout";

/// The checkout of a result that is not in the Store yet, without conflicts:
/// its new Trees and file lengths come from `bundle`, the lengths of the base's
/// files from their projection, everything else from admitted metadata.
pub(super) fn proposed_projection(
    reader: &NativeScmReader<'_>,
    bundle: &InstallationBundle,
    base: &[CheckoutProjectionEntry],
) -> Result<Vec<CheckoutProjectionEntry>> {
    let root = bundle.step.root_tree_id();
    let trees: BTreeMap<&TreeId, &Tree> =
        bundle.trees.iter().map(|tree| (tree.id(), tree)).collect();
    let mut lengths: std::collections::HashMap<&FileId, u64> = bundle
        .file_manifests
        .iter()
        .map(|manifest| (manifest.file_id(), manifest.byte_length()))
        .collect();
    lengths.extend(base.iter().filter_map(|entry| match &entry.content {
        CheckoutProjectionContent::File {
            file_id,
            byte_length,
            ..
        } => Some((file_id, *byte_length)),
        _ => None,
    }));
    let mut stored_lengths = BTreeMap::<FileId, u64>::new();
    let mut entries = Vec::new();
    let mut pending = vec![(String::new(), root.clone(), 0usize)];
    while let Some((prefix, id, depth)) = pending.pop() {
        if depth > 128 || entries.len() + pending.len() >= layrs_core::scm::MAX_CHECKOUT_ENTRIES {
            return Err(NativeClientError::InvalidState(
                "result exceeds checkout limits",
            ));
        }
        let stored;
        let tree = match trees.get(&id) {
            Some(tree) => *tree,
            None => {
                stored = reader
                    .get_tree(&id)?
                    .ok_or(NativeClientError::Missing("result Tree"))?;
                &stored
            }
        };
        // Recorded lengths of this Tree's stored Files, one batched query.
        let unknown: Vec<&FileId> = tree
            .entries()
            .iter()
            .filter_map(|entry| entry.target().file_id())
            .filter(|file| !lengths.contains_key(file) && !stored_lengths.contains_key(*file))
            .collect();
        if !unknown.is_empty() {
            stored_lengths.extend(reader.file_lengths_metadata(unknown)?);
        }
        for entry in tree.entries() {
            let path = if prefix.is_empty() {
                entry.name().as_str().to_owned()
            } else {
                format!("{prefix}/{}", entry.name().as_str())
            };
            let content = match entry.target() {
                TreeEntryTarget::Tree { tree_id } => {
                    pending.push((path, tree_id.clone(), depth + 1));
                    continue;
                }
                TreeEntryTarget::File { file_id } => CheckoutProjectionContent::File {
                    byte_length: match lengths.get(file_id) {
                        Some(length) => *length,
                        None => *stored_lengths
                            .get(file_id)
                            .ok_or(NativeClientError::Missing("result File"))?,
                    },
                    file_id: file_id.clone(),
                    executable: entry.executable(),
                },
                TreeEntryTarget::Symlink { symlink_id } => CheckoutProjectionContent::Symlink {
                    target: reader
                        .get_symlink(symlink_id)?
                        .ok_or(NativeClientError::Missing("result Symlink"))?
                        .target()
                        .to_owned(),
                },
                TreeEntryTarget::Conflict { .. } => {
                    return Err(NativeClientError::InvalidState(
                        "result has unresolved conflicts",
                    ))
                }
                TreeEntryTarget::Tombstone { .. } => {
                    return Err(NativeClientError::InvalidState(UNREPRESENTABLE))
                }
            };
            entries.push(CheckoutProjectionEntry { path, content });
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    if &projection_tree_id(&entries)? != root {
        return Err(NativeClientError::InvalidState(UNREPRESENTABLE));
    }
    Ok(entries)
}

type ProjectionKey = (String, String, SpaceId, StepId);

/// Last few admitted Step projections read by this process (see
/// `read_step_projection`).
#[allow(clippy::type_complexity)]
fn projection_cache(
) -> &'static std::sync::Mutex<Vec<(ProjectionKey, std::sync::Arc<Vec<CheckoutProjectionEntry>>)>> {
    #[allow(clippy::type_complexity)]
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<Vec<(ProjectionKey, std::sync::Arc<Vec<CheckoutProjectionEntry>>)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Maintenance (council s36, A): reads the projection of each Step a
/// Worktree or Room stands on (`bases`, by Space) through the persistent
/// cache, so that a value the maintenance made unreadable (a consolidation
/// retires the packs it names files in) is rebuilt there, not by the next
/// command. Best effort: a failure leaves the next command to rebuild it.
/// The first `KEPT_COMPLETE` bases only, each in a Store session of its own
/// (council s37): the cache keeps no more complete projections, and a later
/// one would evict one warmed before; other commands wait for no warm-up.
pub fn warm_step_projections(store_root: &std::path::Path, bases: &[(SpaceId, StepId)]) {
    let _span = layrs_store_local::perf::span("projection.warm");
    for (space, step) in bases
        .iter()
        .take(layrs_store_local::scm_v1::projection_cache::KEPT_COMPLETE)
    {
        let Ok(store) = layrs_store_local::scm_v1::open(store_root) else {
            return;
        };
        let Ok(reader) = NativeScmReader::new(&store) else {
            return;
        };
        let _ = read_admitted_step_projection(&reader, space, step, Some(store_root));
    }
}

/// The admitted Step's checkout projection. With `cache` (the Store root),
/// the persistent projection cache answers by root Tree when it holds a
/// sound entry; a sample of hits (every hit in debug builds) is checked
/// against a recomputation and a differing entry is deleted.
pub(super) fn read_admitted_step_projection(
    reader: &NativeScmReader<'_>,
    space: &SpaceId,
    step: &StepId,
    cache: Option<&std::path::Path>,
) -> Result<Vec<CheckoutProjectionEntry>> {
    let _span = layrs_store_local::perf::span("projection.read_step");
    if !reader.object_admitted_to_space(&StoreObjectId::Step(step.clone()), space)? {
        return Err(NativeClientError::Missing("Step admitted to this Space"));
    }
    let step = reader
        .get_step(step)?
        .ok_or(NativeClientError::Missing("Step"))?;
    let root_tree = step.root_tree_id();
    use layrs_store_local::scm_v1::projection_cache;
    // Derived data only: without them, cached projections that name files
    // by their pack records are not read, and new ones name files by id.
    let refs = cache.and_then(|_| reader.file_record_refs().ok()).flatten();
    let refs = refs
        .as_ref()
        .map(|refs| refs as &dyn projection_cache::FileRefs);
    if let Some(root) = cache {
        if let Some(cached) = projection_cache::load(root, root_tree, refs) {
            if !sample_cache_hit() {
                layrs_store_local::perf::count("projection_cache.hit", 1);
                return Ok(cached);
            }
            let computed = match project_tree(reader, root_tree) {
                Ok(computed) => computed,
                // A registered pack is unreadable (council s17, B1a): the
                // check cannot be made; the cached projection, validated
                // when it was written, answers.
                Err(NativeClientError::Store(layrs_store::scm::StoreError::Corruption {
                    ..
                })) if reader.catalog_damaged().unwrap_or(false) => {
                    layrs_store_local::perf::count("projection_cache.unverifiable", 1);
                    return Ok(cached);
                }
                Err(error) => return Err(error),
            };
            if computed == cached {
                layrs_store_local::perf::count("projection_cache.sampled_ok", 1);
            } else {
                layrs_store_local::perf::count("projection_cache.mismatch", 1);
                // Replaced in one write (council s12 r1): a busy database
                // cannot leave the wrong value answering.
                match projection_tree_id(&computed) {
                    Ok(projection) => {
                        projection_cache::replace(root, root_tree, &projection, &computed, refs)
                    }
                    Err(_) => projection_cache::remove(root, root_tree),
                }
            }
            return Ok(computed);
        }
    }
    let computed = project_tree(reader, root_tree)?;
    if let Some(root) = cache {
        // Memoized: the walk just validated this projection's Tree.
        let projection = projection_tree_id(&computed)?;
        projection_cache::save(root, root_tree, &projection, &computed, refs);
    }
    Ok(computed)
}

/// Whether this cache hit is checked against a recomputation: one in 64,
/// every one in debug builds (tests).
fn sample_cache_hit() -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static HITS: AtomicU64 = AtomicU64::new(0);
    if cfg!(debug_assertions) {
        return true;
    }
    // Clock ticks can be coarse (100 ns on Windows): mix every bit, then
    // take the top six bits of a multiplicative hash.
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_nanos() as u64)
        ^ std::process::id() as u64
        ^ HITS.fetch_add(1, Ordering::Relaxed).rotate_left(32);
    let mixed = (seed ^ (seed >> 29)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    mixed >> 58 == 0
}

/// Walks a Tree into its checkout projection (metadata only).
fn project_tree(
    reader: &NativeScmReader<'_>,
    root_tree: &layrs_core::scm::TreeId,
) -> Result<Vec<CheckoutProjectionEntry>> {
    let _span = layrs_store_local::perf::span("projection.walk");
    let mut pending = vec![(String::new(), root_tree.clone(), 0usize)];
    let mut seen = BTreeSet::new();
    let mut files = BTreeMap::<FileId, u64>::new();
    let mut result = Vec::new();
    let mut total = 0u64;
    while let Some((prefix, id, depth)) = pending.pop() {
        if depth > 128
            || seen.len() + result.len() + pending.len() >= layrs_core::scm::MAX_CHECKOUT_ENTRIES
        {
            return Err(NativeClientError::InvalidState(
                "checkout projection exceeds limits",
            ));
        }
        if !seen.insert((prefix.clone(), id.clone())) {
            return Err(NativeClientError::InvalidState(
                "duplicate checkout Tree placement",
            ));
        }
        let tree = reader
            .get_tree(&id)?
            .ok_or(NativeClientError::Missing("Tree"))?;
        // Metadata only: a projection names files and sizes. Bytes are
        // verified where they are used (materialization's VerifiedWriter,
        // readers). One batched query per Tree, not two per file.
        let unknown: Vec<&FileId> = tree
            .entries()
            .iter()
            .filter_map(|entry| match entry.target() {
                TreeEntryTarget::File { file_id } if !files.contains_key(file_id) => Some(file_id),
                _ => None,
            })
            .collect();
        if !unknown.is_empty() {
            files.extend(reader.file_lengths_metadata(unknown)?);
        }
        for entry in tree.entries() {
            let path = if prefix.is_empty() {
                entry.name().as_str().to_owned()
            } else {
                format!("{prefix}/{}", entry.name().as_str())
            };
            let content = match entry.target() {
                TreeEntryTarget::Tree { tree_id } => {
                    pending.push((path, tree_id.clone(), depth + 1));
                    continue;
                }
                TreeEntryTarget::File { file_id } => {
                    let length = *files
                        .get(file_id)
                        .ok_or(NativeClientError::Missing("File"))?;
                    CheckoutProjectionContent::File {
                        file_id: file_id.clone(),
                        byte_length: length,
                        executable: entry.executable(),
                    }
                }
                TreeEntryTarget::Symlink { symlink_id } => CheckoutProjectionContent::Symlink {
                    target: reader
                        .get_symlink(symlink_id)?
                        .ok_or(NativeClientError::Missing("Symlink"))?
                        .target()
                        .to_owned(),
                },
                TreeEntryTarget::Tombstone { .. } => continue,
                TreeEntryTarget::Conflict { .. } => {
                    return Err(NativeClientError::InvalidState(
                        "unresolved conflict cannot be projected",
                    ))
                }
            };
            total = total
                .checked_add(match &content {
                    CheckoutProjectionContent::File { byte_length, .. } => *byte_length,
                    CheckoutProjectionContent::Symlink { target } => target.len() as u64,
                })
                .ok_or(NativeClientError::InvalidState(
                    "checkout projection size overflow",
                ))?;
            result.push(CheckoutProjectionEntry { path, content });
            if result.len() + pending.len() > layrs_core::scm::MAX_CHECKOUT_ENTRIES {
                return Err(NativeClientError::InvalidState(
                    "checkout projection exceeds limits",
                ));
            }
        }
    }
    result.sort_by(|a, b| a.path.cmp(&b.path));
    projection_tree_id(&result)?;
    Ok(result)
}
