//! Explicit expansion keeps the observed Step and exact authorization unchanged.
use super::*;
use layrs_store_local::projection::VersionedProjection;

impl NativeRemote {
    /// Expand intent and hydrate available selected leaves atomically. If policy
    /// changed, receive/reauthorize first. Existing files/captures are preserved;
    /// pending publication must finish before changing its bound generation.
    pub fn expand_projection_selection(
        &self,
        store: &ProjectionStore,
        expected_generation: u64,
        selection: &ProjectionSelection,
    ) -> RemoteResult<VersionedProjection> {
        self.require_origin(store)?;
        require_settled(store)?;
        let (before, old_selection) = store.state_with_selection().map_err(local)?;
        if before.generation != expected_generation {
            return Err(NativeRemoteError::Invalid(
                "selection expansion generation changed",
            ));
        }
        let selection = selection
            .normalized(before.snapshot.path_semantics)
            .map_err(local)?;
        if !selection.is_expansion_of(&old_selection) {
            return Err(NativeRemoteError::Invalid(
                "selection shrink is not supported",
            ));
        }
        selection
            .validate_snapshot(&before.snapshot)
            .map_err(local)?;
        let base = self.projection_base(store)?;
        require_observed(&base, &before.snapshot)?;
        let mut target = before.snapshot.clone();
        for entry in &mut target.entries {
            if selection.includes(&entry.path)
                && entry.state == EntryState::Unavailable
                && matches!(entry.target, Some(TreeEntryTarget::File { .. }))
                && !(cfg!(windows) && entry.executable)
            {
                entry.state = EntryState::Materialized;
            }
        }
        let files = Downloads::new(self, &base).installation(&target, Some(&before.snapshot))?;
        self.with_same_rights(&base)?;
        store
            .expand_selection(
                expected_generation,
                &selection,
                &target,
                &mut |path, out| files.write(path, out),
            )
            .map_err(local)
    }
}
