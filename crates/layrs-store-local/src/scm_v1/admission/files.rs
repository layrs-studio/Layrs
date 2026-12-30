//! Whether a File is closed in a Space: some admitted manifest of it has all
//! its chunks there. Answered in bulk for the Files of the batch's Trees.
use super::*;

/// Files of one Tree asked for by id rather than by reading its base Tree.
const FILES_WORTH_A_BASE: usize = 16;
/// What a Tree and its base hold under one name: Files, and folders (the
/// Tree's, the base's).
type SharedWithBase<'a> = (Vec<&'a FileId>, Vec<(TreeId, TreeId)>);

impl<'a> CompositeAdmissionResolver<'a> {
    /// Whether `file_id` was proven closed in `space` from the bitmaps and has
    /// no manifest in this batch.
    pub(super) fn durably_closed(&self, file_id: &FileId, space: &SpaceId) -> bool {
        !self.manifests_by_file.contains_key(file_id)
            && self.durably_closed_files.lock().is_ok_and(|proven| {
                proven
                    .get(space)
                    .is_some_and(|files| files.contains(file_id))
            })
    }

    /// Answers, in bulk, the per-File metadata questions that validating the
    /// batch's Trees asks one File at a time: presence (Tree validation) and
    /// the admission closure. Only Files without a manifest in this batch are
    /// prefetched, and only sound answers are cached. A File a durably admitted
    /// manifest closes (from the bitmaps) needs no manifest id; the others take
    /// the exact path, whose decisions are the per-File path's.
    pub(super) fn prefetch_tree_files(&self) -> Result<()> {
        let _span = crate::perf::span("validate.prefetch_tree_files");
        let mut files: Vec<&FileId> = Vec::new();
        for object in self.batch.canonical_objects() {
            if let CanonicalObject::Tree(tree) = object {
                for entry in tree.entries() {
                    if let Some(file) = entry.target().file_id() {
                        if !self.manifests_by_file.contains_key(file) {
                            files.push(file);
                        }
                    }
                }
            }
        }
        if files.is_empty() {
            return Ok(());
        }
        // Sorted and unique, as a set would give, without its inserts.
        files.sort_unstable();
        files.dedup();
        let spaces: BTreeSet<&SpaceId> = self
            .batch
            .admissions()
            .iter()
            .map(|a| a.space_id())
            .collect();
        // A batch that admits manifests it does not carry charges their
        // closures as manifests: its Files take the exact path, so each
        // manifest is charged once. A carried manifest's File is not among
        // `files` (its closure is the manifest's), so a step admitting the
        // manifests of its new content keeps the proof by existence.
        let admits_manifests = self.batch.admissions().iter().any(|admission| {
            matches!(admission.object_id(), StoreObjectId::FileManifest(_))
                && self.overlay_object(admission.object_id()).is_none()
        });
        // Beside an unreadable pack, a durable admission does not prove a
        // manifest's chunks readable: every File takes the per-File path, which
        // checks them.
        let durable_proves = self.reader.durable_admission_proves_closure()?;
        let bases: Vec<(&SpaceId, HashSet<&FileId>)> = spaces
            .into_iter()
            .map(|space| {
                let proven = if self.trusts_bases && durable_proves && !admits_manifests {
                    self.files_of_durable_bases(space)
                } else {
                    HashSet::new()
                };
                (space, proven)
            })
            .collect();
        let asked: Vec<&FileId> = files
            .iter()
            .copied()
            .filter(|file| !bases.iter().any(|(_, proven)| proven.contains(file)))
            .collect();
        let present = self.reader.files_present_metadata(&asked)?;
        if let Ok(mut cache) = self.verified_files.lock() {
            let proven = bases.iter().flat_map(|(_, proven)| proven.iter().copied());
            cache.extend(proven.cloned().chain(present).map(|file| (file, true)));
        }
        if !durable_proves {
            return Ok(());
        }
        for (space, proven) in bases {
            // Files a durably admitted manifest closes need no manifest id; the
            // others take the exact path.
            if admits_manifests {
                self.prefetch_admitted_manifests(&files, space)?;
                continue;
            }
            let asked: Vec<&FileId> = files
                .iter()
                .copied()
                .filter(|file| !proven.contains(file))
                .collect();
            let closed = self.reader.files_durably_closed_metadata(&asked, space)?;
            #[cfg(any(test, feature = "test-support"))]
            EXISTENCE_PROOFS.with(|count| count.set(count.get() + proven.len() + closed.len()));
            let remaining: Vec<&FileId> = asked
                .into_iter()
                .filter(|file| !closed.contains(*file))
                .collect();
            if let Ok(mut files) = self.durably_closed_files.lock() {
                files
                    .entry(space.clone())
                    .or_default()
                    .extend(proven.into_iter().cloned().chain(closed));
            }
            self.prefetch_admitted_manifests(&remaining, space)?;
        }
        Ok(())
    }

    /// The Files without a manifest in this batch that its Trees share with
    /// a Tree durably admitted to `space`, at the same path below a parent
    /// of the batch's Step. That admission proved each present and closed in
    /// `space`, and nothing withdraws it (the induction `validate_admission`
    /// ends its walk on), so validation asks only for the Files a Step
    /// changed, not for its whole folders. A base that cannot be read proves
    /// nothing.
    pub(super) fn files_of_durable_bases(&self, space: &SpaceId) -> HashSet<&'a FileId> {
        let _span = crate::perf::span("validate.durable_bases");
        let tree_of = |id: &TreeId| match self.objects.get(&StoreObjectId::Tree(id.clone())) {
            Some(&CanonicalObject::Tree(tree)) => Some(tree),
            _ => None,
        };
        let mut proven = HashSet::new();
        for object in self.batch.canonical_objects() {
            let CanonicalObject::Step(step) = object else {
                continue;
            };
            for parent in step.parent_step_ids() {
                let parent = StoreObjectId::Step(parent.clone());
                if self.overlay_object(&parent).is_some() {
                    continue;
                }
                let Ok(Some(CanonicalObject::Step(parent))) = self.object(&parent) else {
                    continue;
                };
                // Each Tree of the batch is compared once per parent, those of
                // one depth together.
                let mut compared = HashSet::new();
                let mut pending =
                    vec![(step.root_tree_id().clone(), parent.root_tree_id().clone())];
                while !pending.is_empty() {
                    let mut asked = Vec::new();
                    for (id, base) in std::mem::take(&mut pending) {
                        let Some(tree) = tree_of(&id).filter(|_| id != base) else {
                            continue;
                        };
                        // Asking for a few Files costs less than reading a base.
                        let (mut unproven, mut folders) = (0, false);
                        for entry in tree.entries() {
                            let target = entry.target();
                            unproven +=
                                usize::from(target.file_id().is_some_and(|f| !proven.contains(f)));
                            folders |= target.tree_id().is_some_and(|id| tree_of(id).is_some());
                        }
                        if unproven <= FILES_WORTH_A_BASE && !folders {
                            continue;
                        }
                        let admitted = StoreObjectId::Tree(base.clone());
                        if compared.insert(id)
                            && matches!(
                                self.reader.object_admitted_metadata(&admitted, space),
                                Ok(true)
                            )
                        {
                            asked.push((tree, base));
                        }
                    }
                    for (files, folders) in self.shared_with_bases(&asked) {
                        proven.extend(files);
                        pending.extend(folders);
                    }
                }
            }
        }
        proven
    }

    /// For each Tree and its base, read from the Store: the Files both hold
    /// under one name (without those with a manifest in this batch), and the
    /// folders both have there. On a few threads: reading a base is mostly
    /// hashing and decoding it.
    pub(super) fn shared_with_bases(
        &self,
        asked: &[(&'a layrs_core::scm::Tree, TreeId)],
    ) -> Vec<SharedWithBase<'a>> {
        let (reader, carried) = (self.reader, &self.manifests_by_file);
        let compare = |(tree, base): &(&'a layrs_core::scm::Tree, TreeId)| {
            let Some(base) = reader.get_tree(base).ok().flatten() else {
                return Ok(None);
            };
            let (mut files, mut folders) = (Vec::new(), Vec::new());
            for entry in tree.entries() {
                let target = entry.target();
                let Some(old) = base.entry_named(entry.name().as_str()) else {
                    continue;
                };
                if let Some(file) = target.file_id() {
                    if old.target().file_id() == Some(file) && !carried.contains_key(file) {
                        files.push(file);
                    }
                } else if let (Some(id), Some(old)) = (target.tree_id(), old.target().tree_id()) {
                    folders.push((id.clone(), old.clone()));
                }
            }
            Ok::<_, std::convert::Infallible>(Some((files, folders)))
        };
        let Ok(shared) = crate::in_parallel(asked, 1, compare);
        shared.into_iter().flatten().collect()
    }

    /// Caches, in one batched metadata query, the durably admitted manifest
    /// of each File without a manifest in this batch (the choice
    /// `admissible_manifest_for_file` makes for such a File). Files left out
    /// keep the per-File path.
    pub(super) fn prefetch_admitted_manifests(
        &self,
        files: &[&FileId],
        space: &SpaceId,
    ) -> Result<()> {
        // Beside an unreadable pack an admitted manifest's chunks may be lost:
        // every caller (Tree Files, Weave closure) takes the per-File path,
        // which checks them.
        if !self.reader.durable_admission_proves_closure()? {
            return Ok(());
        }
        let unknown: Vec<&FileId> = {
            let cache = self.file_manifest_cache.lock().ok();
            let known = cache.as_ref().and_then(|cache| cache.get(space));
            files
                .iter()
                .copied()
                .filter(|file| !self.manifests_by_file.contains_key(*file))
                .filter(|file| known.is_none_or(|known| !known.contains_key(*file)))
                .collect()
        };
        if unknown.is_empty() {
            return Ok(());
        }
        let admitted = self.reader.admitted_manifests_metadata(&unknown, space)?;
        if let Ok(mut cache) = self.file_manifest_cache.lock() {
            cache.entry(space.clone()).or_default().extend(
                admitted
                    .into_iter()
                    .map(|(file, manifest)| (file, Some(manifest))),
            );
        }
        Ok(())
    }

    /// A FileId in an admitted Tree is existentially closed by the
    /// lexicographically smallest verified manifest that is itself admitted to
    /// the same Space and whose complete chunk list is admitted there.
    pub(super) fn admissible_manifest_for_file(
        &self,
        file_id: &FileId,
        space: &SpaceId,
    ) -> Result<Option<FileManifestId>> {
        if let Some(cached) = self
            .file_manifest_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(space)?.get(file_id).cloned())
        {
            return Ok(cached);
        }
        let mut candidates = self
            .manifests_by_file
            .get(file_id)
            .cloned()
            .unwrap_or_default();
        // Durable manifests were verified (with their chunks) when installed;
        // list them from metadata instead of re-hashing every chunk.
        candidates.extend(self.reader.file_manifest_ids_metadata(file_id)?);
        let durable_proves = self.reader.durable_admission_proves_closure()?;
        let mut selected = None;
        for manifest_id in candidates {
            let object_id = StoreObjectId::FileManifest(manifest_id.clone());
            // A durably admitted manifest had this exact check (file identity,
            // manifest validity, every chunk admitted) when its batch was
            // validated; admissions are never deleted. Same selection, decided
            // from metadata before reading the object; beside an unreadable
            // pack, the chunks are checked again.
            if durable_proves && self.reader.object_admitted_metadata(&object_id, space)? {
                selected = Some(manifest_id);
                break;
            }
            if !self.object_admitted_result(&object_id, space)? {
                continue;
            }
            let object = self.borrowed_object(&object_id)?;
            let Some(CanonicalObject::FileManifest(manifest)) = object.as_deref() else {
                continue;
            };
            if manifest.file_id() != file_id
                || validate_file_manifest_admission(manifest, self).is_err()
            {
                if let Some(error) = self.take_failure() {
                    return Err(error);
                }
                continue;
            }
            let mut chunks_closed = true;
            for chunk in manifest.chunks() {
                if !self.object_admitted_result(
                    &StoreObjectId::ChunkRaw(chunk.chunk_id().clone()),
                    space,
                )? {
                    chunks_closed = false;
                    break;
                }
            }
            if chunks_closed {
                selected = Some(manifest_id);
                break;
            }
        }
        if let Ok(mut cache) = self.file_manifest_cache.lock() {
            cache
                .entry(space.clone())
                .or_default()
                .insert(file_id.clone(), selected.clone());
        }
        Ok(selected)
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub(super) static EXISTENCE_PROOFS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Test support: Files that batch validation on this thread proved closed by
/// existence, since the thread started.
#[cfg(any(test, feature = "test-support"))]
pub fn existence_proofs_on_this_thread() -> usize {
    EXISTENCE_PROOFS.with(std::cell::Cell::get)
}
