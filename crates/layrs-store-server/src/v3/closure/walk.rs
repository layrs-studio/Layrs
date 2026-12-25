//! Walks the closure of the Trees a transaction names: each object is read and
//! proven once, level by level, then the files these levels named.
use super::*;
use layrs_core::scm::Step;
use layrs_weave::graph_merge::PlannedConflict;
use std::collections::btree_map::Entry;

const MAX_OBJECTS: usize = 100_000;

pub(super) struct ClosureWalk<'a> {
    repo: &'a PgV3Repository,
    space: &'a SpaceId,
    known_steps: &'a BTreeMap<StepId, Step>,
    new_steps: &'a BTreeSet<StepId>,
    pub(super) closure: VerifiedClosure,
    /// Objects named by those read, not read yet.
    pending: BTreeSet<(ObjectId, ObjectKind)>,
    files: BTreeSet<FileId>,
    /// The files whose bytes prove a Conflict.
    payload_ids: BTreeSet<FileId>,
    payload: BTreeMap<FileId, Vec<u8>>,
    payload_bytes: u64,
    pub(super) canonical_bytes: u64,
    content_bytes: u64,
    verification_bytes: u64,
}

impl<'a> ClosureWalk<'a> {
    pub(super) fn new(
        repo: &'a PgV3Repository,
        space: &'a SpaceId,
        roots: Vec<ObjectId>,
        known_steps: &'a BTreeMap<StepId, Step>,
        new_steps: &'a BTreeSet<StepId>,
    ) -> Self {
        Self {
            repo,
            space,
            known_steps,
            new_steps,
            closure: VerifiedClosure {
                objects: BTreeMap::new(),
                trees: vec![],
                conflicts: BTreeSet::new(),
                conflict_edges: vec![],
                conflict_documents: BTreeMap::new(),
            },
            pending: roots.into_iter().map(|id| (id, ObjectKind::Tree)).collect(),
            files: BTreeSet::new(),
            payload_ids: BTreeSet::new(),
            payload: BTreeMap::new(),
            payload_bytes: 0,
            canonical_bytes: 0,
            content_bytes: 0,
            verification_bytes: 0,
        }
    }

    pub(super) async fn run(&mut self) -> V3StoreResult<()> {
        while !self.pending.is_empty() {
            self.enter_level().await?;
        }
        self.enter_files().await?;
        for conflict in self.closure.conflict_documents.values() {
            conflict
                .validate_payload(&self.payload, None)
                .map_err(corrupt)?;
        }
        Ok(())
    }

    async fn enter_level(&mut self) -> V3StoreResult<()> {
        let repo = self.repo;
        let level = std::mem::take(&mut self.pending);
        let ids = level.iter().map(|(id, _)| id.as_str()).collect();
        let descriptors = load_descriptors(repo, self.space, ids).await?;
        let mut entered = Vec::new();
        for (id, kind) in level {
            if let Some(known) = self.closure.objects.get(&id) {
                if known.kind != kind {
                    return Err(V3StoreError::IdentityMismatch);
                }
                continue;
            }
            let descriptor = descriptors.get(id.as_str()).ok_or(V3StoreError::NotFound)?;
            if descriptor.kind != kind {
                return Err(V3StoreError::IdentityMismatch);
            }
            charge_closure(&mut self.canonical_bytes, descriptor.canonical_byte_len)?;
            self.closure.objects.insert(id, descriptor.clone());
            entered.push(descriptor);
            self.check_objects()?;
        }
        let mut read = read_ahead(repo, entered.iter().copied());
        for descriptor in &entered {
            let bytes = read.next().await.expect("one read per object")?;
            match descriptor.kind {
                ObjectKind::Conflict => {
                    self.enter_conflict(descriptor.object_id.clone(), &bytes)
                        .await?;
                }
                ObjectKind::Tombstone => {
                    let value: Tombstone = serde_json::from_slice(&bytes).map_err(corrupt)?;
                    if value.previous_object_id().is_some() {
                        return Err(V3StoreError::InvalidDescriptor(
                            "Tombstone history closure admission is not yet supported".into(),
                        ));
                    }
                }
                ObjectKind::Tree => self.enter_tree(&bytes)?,
                _ => {}
            }
        }
        Ok(())
    }

    fn enter_tree(&mut self, bytes: &[u8]) -> V3StoreResult<()> {
        let tree: Tree = serde_json::from_slice(bytes).map_err(corrupt)?;
        for entry in tree.entries() {
            let (id, kind) = match entry.target() {
                TreeEntryTarget::Tree { tree_id } => (tree_id.as_str(), ObjectKind::Tree),
                TreeEntryTarget::Symlink { symlink_id } => {
                    (symlink_id.as_str(), ObjectKind::Symlink)
                }
                TreeEntryTarget::Tombstone { tombstone_id } => {
                    (tombstone_id.as_str(), ObjectKind::Tombstone)
                }
                TreeEntryTarget::Conflict { conflict_id } => {
                    (conflict_id.as_str(), ObjectKind::Conflict)
                }
                TreeEntryTarget::File { file_id } => {
                    self.files.insert(file_id.clone());
                    continue;
                }
            };
            self.pending.insert((
                ObjectId::parse(id).map_err(|_| V3StoreError::IdentityMismatch)?,
                kind,
            ));
        }
        self.closure.trees.push(tree);
        if self.pending.len() > MAX_OBJECTS {
            return Err(V3StoreError::LimitExceeded {
                resource: "transaction closure queue",
                limit: MAX_OBJECTS as u64,
            });
        }
        Ok(())
    }

    async fn enter_conflict(&mut self, id: ObjectId, bytes: &[u8]) -> V3StoreResult<()> {
        let conflict = PlannedConflict::from_canonical_bytes(bytes).map_err(corrupt)?;
        conflicts::verify_origins(self.repo, self.space, &conflict, self.known_steps).await?;
        self.payload_ids
            .extend(conflicts::required_files(&conflict)?);
        let document = conflict.document();
        let mut edges = Vec::new();
        for role in ["bases", "sides"] {
            for term in document[role].as_array().expect("validated terms") {
                let step = StepId::parse(
                    term["provenance"]["stepId"]
                        .as_str()
                        .expect("validated Step"),
                )
                .map_err(|_| V3StoreError::IdentityMismatch)?;
                self.enter_origin(&step).await?;
                for placed in term["values"].as_array().expect("validated placements") {
                    let value = &placed["value"];
                    let kind = match value["kind"].as_str().expect("validated term kind") {
                        "absent" => continue,
                        "file" => None,
                        "tree" => Some(ObjectKind::Tree),
                        _ => Some(ObjectKind::Symlink),
                    };
                    let target = value["objectId"].as_str().expect("validated term object");
                    if let Some(kind) = kind {
                        let target =
                            ObjectId::parse(target).map_err(|_| V3StoreError::IdentityMismatch)?;
                        self.pending.insert((target.clone(), kind));
                        edges.push((Some(target), None));
                    } else {
                        let file =
                            FileId::parse(target).map_err(|_| V3StoreError::IdentityMismatch)?;
                        self.files.insert(file.clone());
                        edges.push((None, Some(file)));
                    }
                }
            }
        }
        for file in conflict.payload_file_ids().map_err(corrupt)? {
            self.files.insert(file.clone());
            edges.push((None, Some(file)));
        }
        edges.sort();
        edges.dedup();
        self.closure.conflicts.insert(conflict.id());
        self.closure
            .conflict_documents
            .insert(conflict.id(), conflict);
        self.closure.conflict_edges.push((id, edges));
        Ok(())
    }

    /// A Step a Conflict comes from: known, and in this Space already unless
    /// the transaction brings it.
    async fn enter_origin(&mut self, step: &StepId) -> V3StoreResult<()> {
        if !self.known_steps.contains_key(step) {
            return Err(V3StoreError::NotFound);
        }
        if self.new_steps.contains(step) {
            return Ok(());
        }
        let origin = ObjectId::parse(step.as_str()).expect("typed Step ID");
        let Entry::Vacant(slot) = self.closure.objects.entry(origin) else {
            return Ok(());
        };
        let descriptor = load_space_descriptor(self.repo.pool(), self.space, slot.key()).await?;
        if descriptor.kind != ObjectKind::Step {
            return Err(V3StoreError::IdentityMismatch);
        }
        charge_closure(&mut self.canonical_bytes, descriptor.canonical_byte_len)?;
        let bytes =
            read_canonical_object(self.repo.cas().as_ref(), &descriptor, MAX_OBJECT_BYTES).await?;
        let record: Step = serde_json::from_slice(&bytes).map_err(corrupt)?;
        if record.id() != step {
            return Err(V3StoreError::IdentityMismatch);
        }
        slot.insert(descriptor);
        Ok(())
    }

    /// Proves one manifest of each file, trying the next when one fails.
    async fn enter_files(&mut self) -> V3StoreResult<()> {
        let (repo, space) = (self.repo, self.space);
        let files: Vec<_> = std::mem::take(&mut self.files).into_iter().collect();
        for files in files.chunks(FILES) {
            let candidates = available_manifests(repo, space, files).await?;
            let ids = candidates.iter().flatten().map(String::as_str).collect();
            let descriptors = load_descriptors(repo, space, ids).await?;
            let mut pending: VecDeque<_> = files.iter().zip(candidates).collect();
            while !pending.is_empty() {
                // Manifests held together are bounded like a single object.
                let (mut tried, mut wanted, mut bytes) = (Vec::new(), Vec::new(), 0);
                while let Some((_, candidates)) = pending.front_mut() {
                    let id = candidates.front().ok_or(V3StoreError::NotFound)?;
                    let descriptor = descriptors.get(id).ok_or(V3StoreError::NotFound)?;
                    bytes += descriptor.canonical_byte_len;
                    if bytes > MAX_OBJECT_BYTES && !tried.is_empty() {
                        break;
                    }
                    candidates.pop_front();
                    tried.extend(pending.pop_front());
                    wanted.push(descriptor);
                }
                let (manifests, chunks) =
                    verified_manifests(repo, space, &wanted, &mut self.verification_bytes).await?;
                for (((file, candidates), descriptor), manifest) in
                    tried.into_iter().zip(wanted).zip(manifests)
                {
                    match manifest {
                        Ok(manifest) if manifest.file_id() != file => {
                            return Err(V3StoreError::IdentityMismatch);
                        }
                        Ok(manifest) => self.enter_manifest(&manifest, descriptor, &chunks).await?,
                        Err(
                            V3StoreError::NotFound
                            | V3StoreError::IdentityMismatch
                            | V3StoreError::CorruptObject(_),
                        ) => pending.push_back((file, candidates)),
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        Ok(())
    }

    async fn enter_manifest(
        &mut self,
        manifest: &FileManifest,
        descriptor: &ObjectDescriptor,
        chunks: &Descriptors,
    ) -> V3StoreResult<()> {
        let file = manifest.file_id();
        if self.payload_ids.contains(file) {
            let bytes = conflicts::read_payload_file(
                self.repo,
                self.space,
                manifest,
                &mut self.payload_bytes,
            )
            .await?;
            self.payload.insert(file.clone(), bytes);
        }
        charge_closure(&mut self.canonical_bytes, descriptor.canonical_byte_len)?;
        self.closure
            .objects
            .insert(descriptor.object_id.clone(), descriptor.clone());
        for chunk in manifest.chunks() {
            let descriptor = &chunks[chunk.chunk_id().as_str()];
            if !self.closure.objects.contains_key(&descriptor.object_id) {
                charge_stream(&mut self.content_bytes, descriptor.canonical_byte_len)?;
                self.closure
                    .objects
                    .insert(descriptor.object_id.clone(), descriptor.clone());
            }
            self.check_objects()?;
        }
        Ok(())
    }

    fn check_objects(&self) -> V3StoreResult<()> {
        if self.closure.objects.len() > MAX_OBJECTS {
            return Err(V3StoreError::LimitExceeded {
                resource: "transaction closure",
                limit: MAX_OBJECTS as u64,
            });
        }
        Ok(())
    }
}

fn corrupt(error: impl std::fmt::Display) -> V3StoreError {
    V3StoreError::CorruptObject(error.to_string())
}
