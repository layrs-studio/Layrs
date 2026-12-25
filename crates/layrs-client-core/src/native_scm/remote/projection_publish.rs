//! Exact, durable publications of a partial checkout's captures, which have no
//! complete local Step.
use super::*;
use layrs_core::projection::{EntryState, ProjectionSnapshot};
use layrs_store_local::projection::{
    CompletedPublication, ProjectionIdentity, ProjectionStore, VersionedProjection,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectionPublicationReceipt {
    pub request_digest: ObjectId,
    pub receipt: SyncTransactionReceipt,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectionPublicationOutcome {
    pub receipt: ProjectionPublicationReceipt,
    pub projection: VersionedProjection,
    pub pending_local_acceptance: bool,
    pub historical: bool,
}
fn local(e: impl std::fmt::Display) -> NativeRemoteError {
    NativeRemoteError::Io(std::io::Error::other(e.to_string()))
}
/// Imported receipts retain the original Worktree correlation. An imported
/// capture without a completed receipt is never submitted from its destination.
pub(super) fn completed_projection_publication(
    store: &ProjectionStore,
    sequence: u64,
) -> RemoteResult<Option<(ProjectionIdentity, CompletedPublication)>> {
    if let Some(completed) = store.imported_publication(sequence).map_err(local)? {
        return Ok(Some(completed));
    }
    store.require_publishable_capture(sequence).map_err(local)?;
    Ok(store
        .completed_publication(sequence)
        .map_err(local)?
        .map(|completed| (store.identity().clone(), completed)))
}
impl NativeRemote {
    pub(super) fn accepted_projection(
        &self,
        store: &ProjectionStore,
        old: &ProjectionSnapshot,
        layer_id: &LayerId,
        base_step_id: &StepId,
        changes: &[PathPatchChange],
        receipt: &SyncTransactionReceipt,
    ) -> RemoteResult<ProjectionSnapshot> {
        let result = receipt
            .view_result
            .0
            .as_ref()
            .ok_or(NativeRemoteError::Invalid(
                "partial publication has no View result",
            ))?;
        if receipt.accepted_step_ids.len() > 1 || result.layer_results.len() != 1 {
            return Err(NativeRemoteError::Invalid(
                "unexpected partial publication result",
            ));
        }
        let layer = &result.layer_results[0];
        if layer.resulting_heads.len() != 1 {
            return Err(NativeRemoteError::Invalid(
                "partial publication requires one resulting head",
            ));
        }
        let step = &layer.resulting_heads[0];
        if &layer.layer_id != layer_id
            || layer.previous_heads != [base_step_id.clone()]
            || receipt
                .accepted_step_ids
                .first()
                .is_some_and(|accepted| accepted != step)
        {
            return Err(NativeRemoteError::Invalid(
                "partial publication Layer mismatch",
            ));
        }
        let current = self.bootstrap(&store.identity().space_id)?;
        if current.principal_id.as_str() != store.identity().principal_id {
            return Err(NativeRemoteError::Invalid("projection principal changed"));
        }
        let (root, entries) = self.collect_projection(&current, step)?;
        let mut next = old.clone();
        next.base_step_id = step.clone();
        next.base_root_tree_id = root;
        for change in changes {
            let entry = next
                .entries
                .iter_mut()
                .find(|e| e.path == change.path)
                .ok_or(NativeRemoteError::Invalid(
                    "patch path missing from local registry",
                ))?;
            entry.target = change.replacement.0.as_ref().map(|e| e.target.clone());
            entry.executable = change.replacement.0.as_ref().is_some_and(|e| e.executable);
            entry.state = if entry.target.is_some() {
                EntryState::Materialized
            } else {
                EntryState::Absent
            };
        }
        // Verify every exact leaf, including the protected ones, without fetching
        // any protected content. Permissions remain the explicitly observed base.
        let expected: BTreeMap<_, _> = next
            .entries
            .iter()
            .filter_map(|e| {
                e.target
                    .as_ref()
                    .map(|t| (e.path.clone(), (t.clone(), e.executable)))
            })
            .collect();
        let actual: BTreeMap<_, _> = entries
            .into_iter()
            .filter(|e| !matches!(e.target, TreeEntryTarget::Tree { .. }))
            .map(|e| (e.path, (e.target, e.executable)))
            .collect();
        if expected != actual {
            return Err(NativeRemoteError::Invalid(
                "published projection differs from exact patch",
            ));
        }
        next.validate().map_err(local)?;
        Ok(next)
    }

    pub(super) fn collect_projection(
        &self,
        base: &SpaceBootstrap,
        step: &StepId,
    ) -> RemoteResult<(TreeId, Vec<ProjectionEntry>)> {
        let mut request = ProjectionPageRequest {
            step_id: step.clone(),
            expected_policy_set_id: base.current_policy_set_id.clone(),
            expected_authorization_epoch: base.authorization_epoch,
            cursor: None,
            limit: 200,
        };
        let mut root = None;
        let mut entries = BTreeMap::new();
        let mut offset = 0u32;
        loop {
            let page = self.projection_page(&base.space_id, &request)?;
            if page.principal_id != base.principal_id
                || page.offset != offset
                || root.as_ref().is_some_and(|r| r != &page.root_tree_id)
            {
                return Err(NativeRemoteError::Invalid(
                    "projection pages changed identity",
                ));
            }
            root = Some(page.root_tree_id);
            offset = offset
                .checked_add(page.entries.len() as u32)
                .filter(|n| *n <= MAX_OBJECTS as u32)
                .ok_or(NativeRemoteError::Invalid("projection exceeds path budget"))?;
            for entry in page.entries {
                if entries.insert(entry.path.clone(), entry).is_some() {
                    return Err(NativeRemoteError::Invalid("projection repeats a path"));
                }
            }
            match page.next_cursor {
                None => break,
                Some(cursor) if request.cursor.as_ref() != Some(&cursor) => {
                    request.cursor = Some(cursor)
                }
                _ => {
                    return Err(NativeRemoteError::Invalid(
                        "projection cursor did not advance",
                    ));
                }
            }
        }
        Ok((
            root.ok_or(NativeRemoteError::Invalid("missing projection root"))?,
            entries.into_values().collect(),
        ))
    }
}
