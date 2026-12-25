//! The closure of an admission: a Space holds an object with all it names.
use super::*;
use crate::scm_v1::references::conflict_references;
use layrs_core::scm::Tree;
use layrs_weave::graph_merge::ConflictReferences;

impl CompositeAdmissionResolver<'_> {
    pub(super) fn validate_admission(&self, space: &SpaceId, root: &StoreObjectId) -> Result<()> {
        if !self.space_exists(space) {
            if let Some(error) = self.take_failure() {
                return Err(error);
            }
            return Err(admission_rejected(root));
        }
        let mut pending = vec![root.clone()];
        let mut visited = HashSet::new();
        // Files closed from the bitmaps, charged one object visit each as their
        // manifest would have been.
        let mut visited_files: HashSet<FileId> = HashSet::new();
        // Beside an unreadable pack the induction below does not hold: a
        // durably admitted object's closure may have been in that pack, so its
        // dependencies are walked.
        let durable_proves = self.reader.durable_admission_proves_closure()?;
        while let Some(object_id) = pending.pop() {
            if self.closed_admissions.lock().is_ok_and(|closed| {
                closed
                    .get(space)
                    .is_some_and(|closed| closed.contains(&object_id))
            }) {
                continue;
            }
            if !visited.insert(object_id.clone()) {
                continue;
            }
            self.admission_visits.charge(1)?;
            // A durable admission row is only written by `insert_admissions`
            // after this same closure validation (including product context)
            // succeeded in its batch, and nothing deletes admissions or CAS
            // objects, so a durably admitted dependency is already closed
            // (induction); fsck checks it again (`fsck/references.rs`). Decided
            // from metadata before reading the object: re-walking durable
            // objects would make each batch O(repo). An object carried by this batch is validated from memory
            // below (strictly more checking than skipping it as durably
            // closed), so only objects outside the batch cost a metadata query.
            // A durable Step stays closed by induction even beside an
            // unreadable pack: `load_step_closure` read every Step this batch's
            // Views reach, and their history is not this batch's to prove; its
            // Trees and Files are re-walked only when reached from what the
            // batch carries.
            if (durable_proves || matches!(object_id, StoreObjectId::Step(_)))
                && &object_id != root
                && self.overlay_object(&object_id).is_none()
                && self.reader.object_admitted_metadata(&object_id, space)?
            {
                crate::perf::count("admission.durable_closed", 1);
                continue;
            }
            // A chunk has no dependencies and no context: its presence is all
            // closure needs. Installed chunks were verified against their id
            // on installation and are verified again at every read, so their
            // bytes are not re-read here (that made a capture re-read itself).
            if matches!(object_id, StoreObjectId::ChunkRaw(_)) {
                if !self.object_admitted_result(&object_id, space)? {
                    return Err(admission_rejected(&object_id));
                }
                continue;
            }
            let object = self
                .borrowed_object(&object_id)?
                .ok_or_else(|| admission_rejected(&object_id))?;
            if let CanonicalObject::Product(product) = &*object {
                self.validate_product_context(space, product)?;
            }
            if !self.object_admitted_result(&object_id, space)? {
                return Err(admission_rejected(&object_id));
            }
            // An object the batch carries is in memory already.
            if matches!(object, Cow::Owned(_)) {
                self.admission_edge_visits
                    .charge(admission_dependency_count(&object))?;
            }
            pending.extend(admission_dependencies(&object));
            let conflict = match &*object {
                CanonicalObject::Conflict(conflict) => conflict_references(conflict)?,
                _ => ConflictReferences::default(),
            };
            let files = match &*object {
                CanonicalObject::Tree(tree) => {
                    self.files_to_close(space, tree, &mut visited_files)?
                }
                _ => conflict.files.iter().collect(),
            };
            for file_id in files {
                let manifest = self
                    .admissible_manifest_for_file(file_id, space)?
                    .ok_or_else(|| admission_rejected(&object_id))?;
                pending.push(StoreObjectId::FileManifest(manifest));
            }
            pending.extend(conflict.trees.into_iter().map(StoreObjectId::Tree));
            pending.extend(conflict.symlinks.into_iter().map(StoreObjectId::Symlink));
        }
        if let Ok(mut closed) = self.closed_admissions.lock() {
            closed.entry(space.clone()).or_default().extend(visited);
        }
        if let Ok(mut charged) = self.charged_files.lock() {
            charged
                .entry(space.clone())
                .or_default()
                .extend(visited_files);
        }
        Ok(())
    }

    /// The Files of `tree` no durable admission closes in `space`. The others
    /// are charged once each, as a visit.
    fn files_to_close<'t>(
        &self,
        space: &SpaceId,
        tree: &'t Tree,
        visited: &mut HashSet<FileId>,
    ) -> Result<Vec<&'t FileId>> {
        let mut files: Vec<_> = tree
            .entries()
            .iter()
            .filter_map(|entry| entry.target().file_id())
            .collect();
        // Each lock once per Tree, not once per File.
        let closed = self.durably_closed_files.lock().ok();
        let closed = closed.as_ref().and_then(|closed| closed.get(space));
        let charged = self.charged_files.lock().ok();
        let charged = charged.as_ref().and_then(|charged| charged.get(space));
        let mut visits = 0;
        files.retain(|file| {
            let open = self.manifests_by_file.contains_key(*file)
                || !closed.is_some_and(|closed| closed.contains(*file));
            if !open && !charged.is_some_and(|charged| charged.contains(*file)) {
                visits += usize::from(visited.insert((*file).clone()));
            }
            open
        });
        crate::perf::count("admission.durable_closed", visits as u64);
        self.admission_visits.charge(visits)?;
        Ok(files)
    }
}

/// The objects `object` names, but those of a Conflict (`conflict_references`)
/// and the Files of a Tree.
pub(super) fn admission_dependencies(object: &CanonicalObject) -> Vec<StoreObjectId> {
    match object {
        CanonicalObject::Product(value) => value.direct_dependencies(),
        CanonicalObject::ChunkRaw(_)
        | CanonicalObject::Symlink(_)
        | CanonicalObject::Tombstone(_)
        | CanonicalObject::Conflict(_) => Vec::new(),
        CanonicalObject::FileManifest(value) => value
            .chunks()
            .iter()
            .map(|entry| StoreObjectId::ChunkRaw(entry.chunk_id().clone()))
            .collect(),
        CanonicalObject::Tree(value) => value
            .entries()
            .iter()
            .filter_map(|entry| {
                let target = entry.target();
                target
                    .tree_id()
                    .map(|id| StoreObjectId::Tree(id.clone()))
                    .or_else(|| {
                        target
                            .conflict_id()
                            .map(|id| StoreObjectId::Conflict(id.clone()))
                    })
                    .or_else(|| {
                        target
                            .symlink_id()
                            .map(|id| StoreObjectId::Symlink(id.clone()))
                    })
                    .or_else(|| {
                        target
                            .tombstone_id()
                            .map(|id| StoreObjectId::Tombstone(id.clone()))
                    })
            })
            .collect(),
        CanonicalObject::Step(value) => {
            let mut dependencies = vec![StoreObjectId::Tree(value.root_tree_id().clone())];
            dependencies.extend(
                value
                    .parent_step_ids()
                    .iter()
                    .cloned()
                    .map(StoreObjectId::Step),
            );
            dependencies
        }
        CanonicalObject::RepositoryView(value) => {
            let mut dependencies: Vec<_> = value
                .layer_heads()
                .iter()
                .flat_map(|heads| heads.step_ids().iter().cloned())
                .map(StoreObjectId::Step)
                .collect();
            for worktree in value.worktrees() {
                dependencies.extend(worktree.base_step_id().cloned().map(StoreObjectId::Step));
                dependencies.extend(
                    worktree
                        .materialized_tree_id()
                        .cloned()
                        .map(StoreObjectId::Tree),
                );
            }
            dependencies
        }
    }
}
