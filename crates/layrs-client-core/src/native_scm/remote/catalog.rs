//! Server navigation contracts: the authorized Space catalog and per-Space UI
//! capabilities. Both are hints for presentation; the server rechecks every
//! action and a cached answer never proves access.
use super::*;

/// Bounds mirrored from `layrs_store_server::v3` (catalog limit and sealed
/// cursor length); the server enforces them as well.
const CATALOG_MAX_LIMIT: u16 = 100;
const CATALOG_CURSOR_MAX_CHARS: usize = 2048;

impl NativeRemote {
    pub fn list_contexts(&self) -> RemoteResult<serde_json::Value> {
        self.get("v3/contexts")
    }

    pub fn create_organisation(
        &self,
        request: &serde_json::Value,
    ) -> RemoteResult<serde_json::Value> {
        self.context_post("v3/organisations", request)
    }

    pub fn create_project(&self, request: &serde_json::Value) -> RemoteResult<serde_json::Value> {
        self.context_post("v3/projects", request)
    }

    fn context_post(
        &self,
        path: &str,
        request: &serde_json::Value,
    ) -> RemoteResult<serde_json::Value> {
        if !request.is_object() || serde_json::to_vec(request)?.len() > 256 * 1024 {
            return Err(NativeRemoteError::Invalid("invalid context request"));
        }
        self.post(path, request)
    }

    pub fn list_spaces(
        &self,
        limit: Option<u16>,
        cursor: Option<&str>,
        context_id: Option<&str>,
    ) -> RemoteResult<serde_json::Value> {
        let mut query = Vec::new();
        if let Some(context) = context_id {
            validate_context_id(context)?;
            query.push(format!("contextId={context}"));
        }
        if let Some(limit) = limit {
            if !(1..=CATALOG_MAX_LIMIT).contains(&limit) {
                return Err(NativeRemoteError::Invalid("invalid catalog page limit"));
            }
            query.push(format!("limit={limit}"));
        }
        if let Some(cursor) = cursor {
            if !is_plain(cursor, 1..=CATALOG_CURSOR_MAX_CHARS, b"_-") {
                return Err(NativeRemoteError::Invalid("invalid catalog cursor"));
            }
            query.push(format!("cursor={cursor}"));
        }
        if query.is_empty() {
            self.get("v3/spaces")
        } else {
            self.get(&format!("v3/spaces?{}", query.join("&")))
        }
    }

    /// Capability hint for one Space. A Space the principal cannot open fails
    /// with service code `not_found`, exactly like a missing Space.
    pub fn space_capabilities(&self, space: &SpaceId) -> RemoteResult<serde_json::Value> {
        self.get(&format!("v3/spaces/{}/capabilities", space.as_str()))
    }
}

pub(super) fn validate_context_id(context: &str) -> RemoteResult<()> {
    if !context.starts_with("workspace:") || !is_plain(context, 11..=128, b"_:-.") {
        return Err(NativeRemoteError::Invalid("invalid context ID"));
    }
    Ok(())
}
