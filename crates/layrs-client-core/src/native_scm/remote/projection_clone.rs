//! Clones a partial checkout. A complete native Workspace is never fabricated.
use super::projection::*;
use super::*;
use layrs_core::projection::{EntryState, PathSemantics, ProjectionSelection};
use layrs_store_local::projection::{ProjectionIdentity, ProjectionStore};
#[path = "projection_selection.rs"]
mod selection;
#[cfg(test)]
#[path = "projection_selection_tests.rs"]
mod selection_tests;

impl NativeRemote {
    /// Explicit partial checkout of one published Step into an empty directory.
    /// Names remain visible in the registry; only authorized regular files are
    /// downloaded. Unsupported values stay unavailable and reserve their paths.
    pub fn clone_projection_into(
        &self,
        root: &Path,
        space: &SpaceId,
        step: &StepId,
    ) -> RemoteResult<ProjectionStore> {
        self.clone_projection_selected_into(root, space, step, &ProjectionSelection::All)
    }
    /// Download only selected, authorized, supported leaves. Structural metadata
    /// remains complete and bounded, preserving every exact remote identity.
    pub fn clone_projection_selected_into(
        &self,
        root: &Path,
        space: &SpaceId,
        step: &StepId,
        selection: &ProjectionSelection,
    ) -> RemoteResult<ProjectionStore> {
        let semantics = if cfg!(windows) {
            PathSemantics::PortableWindows
        } else {
            PathSemantics::CaseSensitive
        };
        let selection = selection.normalized(semantics).map_err(local)?;
        let metadata = std::fs::symlink_metadata(root)?;
        if !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || std::fs::read_dir(root)?.next().is_some()
        {
            return Err(NativeRemoteError::Invalid(
                "partial clone requires an existing empty directory; one that was interrupted \
                 is finished by `layrs partial resume-installation` in its directory, or run \
                 again in another empty directory",
            ));
        }
        let base = self.bootstrap(space)?;
        let target = self.observed_snapshot(&base, step, semantics, &selection)?;
        selection.validate_snapshot(&target).map_err(local)?;
        let files = Downloads::new(self, &base).installation(&target, None)?;
        // No local metadata exists until all required transfers have verified.
        self.with_same_rights(&base)?;
        if std::fs::read_dir(root)?.next().is_some() {
            return Err(NativeRemoteError::Invalid(
                "partial clone destination changed",
            ));
        }
        let identity = ProjectionIdentity {
            store_id: StoreId::parse(format!("store:{}", uuid::Uuid::new_v4()))?,
            worktree_id: WorktreeId::parse(format!("worktree:{}", uuid::Uuid::new_v4()))?,
            space_id: space.clone(),
            origin: self.origin().trim_end_matches('/').into(),
            principal_id: base.principal_id.to_string(),
        };
        let mut initial = target.clone();
        for entry in &mut initial.entries {
            if entry.state == EntryState::Materialized {
                entry.state = EntryState::Unavailable;
            }
        }
        let store =
            ProjectionStore::create_selected(root, identity, initial, selection).map_err(local)?;
        let generation = store.state().map_err(local)?.generation;
        store
            .install_projection(generation, &target, &mut |path, out| files.write(path, out))
            .map_err(local)?;
        Ok(store)
    }
}
