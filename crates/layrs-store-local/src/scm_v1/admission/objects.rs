//! The batch's objects and records over the Store's, and whether a Space holds
//! them.
use super::*;

impl CompositeAdmissionResolver<'_> {
    pub(super) fn overlay_object(&self, id: &StoreObjectId) -> Option<&CanonicalObject> {
        self.objects.get(id).copied()
    }

    /// `object`, without copying one the batch carries.
    pub(super) fn borrowed_object(
        &self,
        id: &StoreObjectId,
    ) -> Result<Option<Cow<'_, CanonicalObject>>> {
        match self.overlay_object(id) {
            Some(object) => Ok(Some(Cow::Borrowed(object))),
            None => Ok(self.object(id)?.map(Cow::Owned)),
        }
    }

    pub(super) fn object(&self, id: &StoreObjectId) -> Result<Option<CanonicalObject>> {
        if let Some(value) = self.overlay_object(id) {
            return Ok(Some(value.clone()));
        }
        if let (StoreObjectId::ChunkRaw(id), Some(source)) = (id, self.chunk_source) {
            if let Some(chunk) = source(id)? {
                if chunk.id() != id {
                    return Err(StoreError::Corruption {
                        message: "prepared chunk identity mismatch".into(),
                    });
                }
                return Ok(Some(CanonicalObject::ChunkRaw(chunk)));
            }
        }
        if let Some(value) = self
            .object_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(id).cloned())
        {
            return Ok(value);
        }
        let value = match id {
            StoreObjectId::ChunkRaw(id) => self
                .reader
                .get_chunk(id)
                .map(|value| value.map(CanonicalObject::ChunkRaw)),
            StoreObjectId::FileManifest(id) => self
                .reader
                .get_file_manifest(id)
                .map(|value| value.map(CanonicalObject::FileManifest)),
            StoreObjectId::Tree(id) => self
                .reader
                .get_tree(id)
                .map(|value| value.map(CanonicalObject::Tree)),
            StoreObjectId::Symlink(id) => self
                .reader
                .get_symlink(id)
                .map(|value| value.map(CanonicalObject::Symlink)),
            StoreObjectId::Tombstone(id) => self
                .reader
                .get_tombstone(id)
                .map(|value| value.map(CanonicalObject::Tombstone)),
            StoreObjectId::Step(id) => self
                .reader
                .get_step(id)
                .map(|value| value.map(CanonicalObject::Step)),
            StoreObjectId::RepositoryView(id) => self
                .reader
                .get_repository_view(id)
                .map(|value| value.map(CanonicalObject::RepositoryView)),
            StoreObjectId::Conflict(id) => self
                .reader
                .get_conflict(id)
                .map(|value| value.map(CanonicalObject::Conflict)),
            StoreObjectId::Product(id) => self
                .reader
                .get_product(id)
                .map(|value| value.map(CanonicalObject::Product)),
        }?;
        // Content must be released between chunks during streaming admission.
        // Cache only metadata; caching ChunkRaw would retain entire large files.
        if !matches!(id, StoreObjectId::ChunkRaw(_)) {
            if let Ok(mut cache) = self.object_cache.lock() {
                cache.insert(id.clone(), value.clone());
            }
        }
        Ok(value)
    }

    pub(super) fn view(&self, id: &RepositoryViewId) -> Result<Option<RepositoryView>> {
        match self.object(&StoreObjectId::RepositoryView(id.clone()))? {
            Some(CanonicalObject::RepositoryView(value)) => Ok(Some(value)),
            Some(_) => Err(StoreError::Corruption {
                message: format!("RepositoryView {id} resolved as another object kind"),
            }),
            None => Ok(None),
        }
    }

    /// The durably admitted View that `view` replaces, in bounded mode: the
    /// expected View of the batch's compare-and-swap that publishes `view`
    /// in its Space, read from the Store. Its unchanged parts need no check
    /// again (`validate_repository_view_admission_beside`). The complete
    /// resolver checks every part.
    pub(super) fn replaced_view(&self, view: &RepositoryView) -> Result<Option<RepositoryView>> {
        if matches!(self.history, History::Complete(_)) {
            return Ok(None);
        }
        let Some(previous) = self
            .batch
            .mutations()
            .iter()
            .find_map(|mutation| match mutation {
                StoreMutation::RepositoryView(cas)
                    if cas.new_view_id() == view.id() && cas.space_id() == view.space_id() =>
                {
                    cas.expected_view_id().cloned()
                }
                _ => None,
            })
        else {
            return Ok(None);
        };
        let id = StoreObjectId::RepositoryView(previous.clone());
        if self.overlay_object(&id).is_some()
            || !self.reader.object_admitted_metadata(&id, view.space_id())?
        {
            return Ok(None);
        }
        Ok(self
            .reader
            .get_repository_view(&previous)?
            .filter(|previous| previous.space_id() == view.space_id()))
    }

    pub(super) fn overlay_entity(&self, kind: &'static str, id: &str) -> Option<&EntityRecord> {
        self.entities.get(&(kind, id.to_owned())).copied()
    }

    pub(super) fn operation(&self, id: &OperationId) -> Result<Option<Operation>> {
        if let Some(EntityRecord::Operation(value)) = self.overlay_entity("Operation", id.as_str())
        {
            return Ok(Some(value.clone()));
        }
        self.reader.get_operation(id)
    }

    pub(super) fn operation_in_space_result(
        &self,
        id: &OperationId,
        space: &SpaceId,
    ) -> Result<bool> {
        Ok(self
            .operation(id)?
            .is_some_and(|value| value.space_id() == space))
    }

    pub(super) fn repository_view_in_space_result(
        &self,
        id: &RepositoryViewId,
        space: &SpaceId,
    ) -> Result<bool> {
        let object_id = StoreObjectId::RepositoryView(id.clone());
        Ok(self
            .view(id)?
            .is_some_and(|value| value.space_id() == space)
            && self.object_admitted_result(&object_id, space)?)
    }

    pub(super) fn admitted_by_batch(&self, object: &StoreObjectId, space: &SpaceId) -> bool {
        self.admissions
            .get(space)
            .is_some_and(|admitted| admitted.contains(object))
    }

    pub(super) fn object_admitted(&self, object: &StoreObjectId, space: &SpaceId) -> bool {
        let result = self.object_admitted_result(object, space);
        self.resolve(result, false)
    }

    pub(super) fn object_admitted_result(
        &self,
        object: &StoreObjectId,
        space: &SpaceId,
    ) -> Result<bool> {
        if let Some(value) = self
            .admitted_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(space)?.get(object).copied())
        {
            return Ok(value);
        }
        let present = match object {
            // Presence only: a chunk's bytes are verified where installed or read.
            StoreObjectId::ChunkRaw(chunk) => {
                self.overlay_object(object).is_some()
                    || self.reader.chunk_present_metadata(chunk)?
                    || self.object(object)?.is_some()
            }
            // A stored Tree: its verified row, as for chunks (its bytes and
            // edges are checked wherever it is read). Decoding every durable
            // Tree of a Weave's closure dominated product validation.
            StoreObjectId::Tree(tree) if self.overlay_object(object).is_none() => {
                self.reader.tree_present_metadata(tree)? || self.object(object)?.is_some()
            }
            _ => self.borrowed_object(object)?.is_some(),
        };
        if !present {
            return Ok(false);
        }
        let durable_tree =
            matches!(object, StoreObjectId::Tree(_)) && self.overlay_object(object).is_none();
        let value = self.admitted_by_batch(object, space)
            || if durable_tree {
                self.reader.object_admitted_metadata(object, space)?
            } else {
                self.reader.object_admitted_to_space(object, space)?
            };
        if let Ok(mut cache) = self.admitted_cache.lock() {
            cache
                .entry(space.clone())
                .or_default()
                .insert(object.clone(), value);
        }
        Ok(value)
    }
}
