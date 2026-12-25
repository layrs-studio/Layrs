//! The closure of an admission: a Space holds an object with all it names.
use super::*;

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
            let visits = self.admission_visits.fetch_add(1, Ordering::Relaxed) + 1;
            require_budget("admission object visits", visits, MAX_ADMISSION_VISITS)?;
            // A durable admission row is only written by `insert_admissions`
            // after this same closure validation (including product context)
            // succeeded in its batch, and nothing deletes admissions or CAS
            // objects, so a durably admitted dependency is already closed
            // (induction). fsck re-checks edge closure (fsck/graphs.rs), not
            // the FileId->manifest->chunk closure. Decided from metadata before
            // reading the object; re-walking durable objects made batches
            // O(repo). An object carried by this batch is validated from memory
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
            let dependencies = admission_dependencies(&object);
            let edge_visits = self
                .admission_edge_visits
                .fetch_add(dependencies.len(), Ordering::Relaxed)
                .saturating_add(dependencies.len());
            require_budget(
                "admission edge visits",
                edge_visits,
                MAX_ADMISSION_EDGE_VISITS,
            )?;
            pending.extend(dependencies);
            if let CanonicalObject::Tree(tree) = &*object {
                let file_ids: Vec<_> = tree
                    .entries()
                    .iter()
                    .filter_map(|entry| entry.target().file_id())
                    .collect();
                let edge_visits = self
                    .admission_edge_visits
                    .fetch_add(file_ids.len(), Ordering::Relaxed)
                    .saturating_add(file_ids.len());
                require_budget(
                    "admission edge visits",
                    edge_visits,
                    MAX_ADMISSION_EDGE_VISITS,
                )?;
                // Each lock once per Tree, not once per File.
                let mut open = Vec::new();
                {
                    let closed_files = self.durably_closed_files.lock().ok();
                    let closed_here = closed_files.as_ref().and_then(|closed| closed.get(space));
                    let charged_files = self.charged_files.lock().ok();
                    let charged_here = charged_files
                        .as_ref()
                        .and_then(|charged| charged.get(space));
                    for file_id in file_ids {
                        let closed = !self.manifests_by_file.contains_key(file_id)
                            && closed_here.is_some_and(|closed| closed.contains(file_id));
                        if !closed {
                            open.push(file_id);
                            continue;
                        }
                        let charged = charged_here.is_some_and(|charged| charged.contains(file_id));
                        if !charged && visited_files.insert(file_id.clone()) {
                            let visits = self.admission_visits.fetch_add(1, Ordering::Relaxed) + 1;
                            require_budget(
                                "admission object visits",
                                visits,
                                MAX_ADMISSION_VISITS,
                            )?;
                            crate::perf::count("admission.durable_closed", 1);
                        }
                    }
                }
                for file_id in open {
                    let manifest = self
                        .admissible_manifest_for_file(file_id, space)?
                        .ok_or_else(|| admission_rejected(&object_id))?;
                    pending.push(StoreObjectId::FileManifest(manifest));
                }
            }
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
}

fn admission_dependencies(object: &CanonicalObject) -> Vec<StoreObjectId> {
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
