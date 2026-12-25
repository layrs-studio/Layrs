//! Restore selected local capture paths under freshly observed current rights.
use super::projection::*;
use super::*;
use layrs_store_local::projection::{
    ProjectionIdentity, ProjectionStore, RestorePreview, RestoreReceipt, RestoreSource,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeProjectionRestorePreview {
    pub schema_version: String,
    pub identity: ProjectionIdentity,
    pub local: RestorePreview,
}
impl NativeRemote {
    pub fn preview_projection_restore(
        &self,
        store: &ProjectionStore,
        generation: u64,
        source: &RestoreSource,
    ) -> RemoteResult<NativeProjectionRestorePreview> {
        let preview = store.preview_restore(generation, source).map_err(local)?;
        self.authorize_projection_restore(store, &preview)?;
        Ok(NativeProjectionRestorePreview {
            schema_version: "layrs.projection-restore-preview.v1".into(),
            identity: store.identity().clone(),
            local: preview,
        })
    }
    pub fn apply_projection_restore(
        &self,
        store: &ProjectionStore,
        preview: &NativeProjectionRestorePreview,
    ) -> RemoteResult<RestoreReceipt> {
        if preview.schema_version != "layrs.projection-restore-preview.v1"
            || preview.identity != *store.identity()
        {
            return Err(NativeRemoteError::Invalid(
                "restore preview identity mismatch",
            ));
        }
        self.authorize_projection_restore(store, &preview.local)?;
        store.apply_restore(&preview.local).map_err(local)
    }
    fn authorize_projection_restore(
        &self,
        store: &ProjectionStore,
        preview: &RestorePreview,
    ) -> RemoteResult<()> {
        self.require_origin(store)?;
        let state = state_at(
            store,
            preview.projection_generation,
            &preview.projection_digest,
        )?;
        if preview.after.is_empty()
            || preview.after.len() > 1024
            || preview.before.keys().ne(preview.after.keys())
        {
            return Err(NativeRemoteError::Invalid("restore preview paths changed"));
        }
        let paths: Vec<_> = preview.after.keys().cloned().collect();
        let identity = store.identity();
        let access = self.observed_access(
            &identity.space_id,
            &identity.principal_id,
            &state.snapshot,
            &paths,
        )?;
        for path in &access {
            let entry = entry_at(&state.snapshot, &path.path)
                .ok_or(NativeRemoteError::Invalid("restore path is unknown"))?;
            if !path.content_readable
                || !path.writable
                || path.target.as_ref() != entry.target.as_ref()
                || path.executable != entry.executable
            {
                return Err(NativeRemoteError::Invalid(
                    "restore current path access denied",
                ));
            }
        }
        // Catch revocation between the first and last page before local mutation.
        require_observed(&self.projection_base(store)?, &state.snapshot)
    }
}
