//! Refresh a partial checkout from a fully authorized structural observation.
//! File transfers finish before the durable local materializer takes its lock.
use super::projection::*;
use super::*;
use layrs_core::projection::EntryState;
use layrs_store_local::projection::{ProjectionStore, VersionedProjection};

impl NativeRemote {
    pub fn receive_projection(
        &self,
        store: &ProjectionStore,
        layer: &LayerId,
    ) -> RemoteResult<VersionedProjection> {
        self.require_origin(store)?;
        require_settled(store)?;
        let (before, selection) = store.state_with_selection().map_err(local)?;
        let base = self.projection_base(store)?;
        let step = single_head(&base, layer)?;
        let semantics = before.snapshot.path_semantics;
        let mut target = self.observed_snapshot(&base, step, semantics, &selection)?;
        // An observed absent destination is valid only for its exact base and
        // authority. Preserve it when nothing remote has changed.
        if before.snapshot.base_step_id == target.base_step_id
            && require_observed(&base, &before.snapshot).is_ok()
        {
            let absent = before.snapshot.entries.iter().filter(|entry| {
                entry.state == EntryState::Absent && entry_at(&target, &entry.path).is_none()
            });
            let absent: Vec<_> = absent.cloned().collect();
            target.entries.extend(absent);
            target.entries.sort_by(|a, b| a.path.cmp(&b.path));
        }
        selection.validate_snapshot(&target).map_err(local)?;
        let files = Downloads::new(self, &base).installation(&target, Some(&before.snapshot))?;
        let current = self.with_same_rights(&base)?;
        if layer_heads(&current, layer)? != [step.clone()] {
            return Err(NativeRemoteError::Invalid("partial receive base changed"));
        }
        store
            .refresh_projection(before.generation, &target, &mut |path, out| {
                files.write(path, out)
            })
            .map_err(local)
    }
}
