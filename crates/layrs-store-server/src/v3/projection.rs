//! Bounded structural traversal. Only Step/Tree bytes are read, even when the
//! subject cannot read any file. Pages are pinned to identity and policy epoch.
use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use layrs_core::scm::{ObjectId, RepoPath, Step, StepId, Tree, TreeEntry, TreeEntryTarget, TreeId};
use layrs_sync::v3::{
    ObjectKind, ProjectionEntry, ProjectionPage, ProjectionPageRequest, ProjectionSchema,
};
use serde::{Deserialize, Serialize};
use sqlx::Row;

mod access;

const MAX_ENTRIES: u32 = 100_000;
/// Read for one page, as much as one Tree may take.
const MAX_BYTES: u64 = super::closure::MAX_OBJECT_BYTES;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Cursor {
    schema_version: ProjectionSchema,
    principal_id: layrs_sync::v3::PrincipalId,
    space_id: layrs_core::scm::SpaceId,
    step_id: StepId,
    root_tree_id: TreeId,
    policy_set_id: ObjectId,
    authorization_epoch: u64,
    offset: u32,
    /// The next entry of each open folder, from the root to the deepest one: a
    /// page only reads the folders it lists from.
    position: Vec<usize>,
}

/// A folder whose entries before `next` were sent, with all below them.
struct OpenFolder {
    path: String,
    tree: Tree,
    next: usize,
}
impl OpenFolder {
    fn child(&self, entry: &TreeEntry) -> V3StoreResult<String> {
        let path = match self.path.as_str() {
            "" => entry.name().to_string(),
            parent => format!("{parent}/{}", entry.name()),
        };
        if path.len() > 4096 || path.split('/').count() > 128 {
            return Err(invalid());
        }
        Ok(path)
    }
}
fn invalid() -> V3StoreError {
    V3StoreError::InvalidDescriptor("invalid projection page or cursor".into())
}

impl PgV3Repository {
    pub async fn projection_page(
        &self,
        principal: &PrincipalContext,
        authority: &SpaceAuthority,
        request: ProjectionPageRequest,
    ) -> V3StoreResult<ProjectionPage> {
        if !(1..=200).contains(&request.limit) {
            return Err(invalid());
        }
        if request.expected_policy_set_id != authority.policy_set_id
            || request.expected_authorization_epoch != authority.authorization_epoch
        {
            return Err(V3StoreError::AuthorizationEpochChanged);
        }
        require_allowed(
            self.authorizer()
                .authorize(&authority.check(principal, V3Action::ReadProjection))
                .await?,
        )?;
        let admitted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM space_steps WHERE space_id=$1 AND step_id=$2)",
        )
        .bind(authority.space_id.as_str())
        .bind(request.step_id.as_str())
        .fetch_one(self.pool())
        .await?;
        if !admitted {
            return Err(V3StoreError::NotFound);
        }
        let mut byte_count = 0;
        let step: Step = serde_json::from_slice(
            &self
                .projection_metadata(
                    authority,
                    request.step_id.as_str(),
                    ObjectKind::Step,
                    &mut byte_count,
                )
                .await?,
        )
        .map_err(|_| V3StoreError::IdentityMismatch)?;
        if step.id() != &request.step_id {
            return Err(V3StoreError::IdentityMismatch);
        }
        let (offset, position) = match decode_cursor(&request, principal, authority, &step)? {
            Some(cursor) => (cursor.offset, cursor.position),
            None => (0, vec![0]),
        };
        let mut open = self
            .open_folders(authority, step.root_tree_id(), &position, &mut byte_count)
            .await?;
        let mut entries: Vec<ProjectionEntry> = Vec::new();
        while let Some(folder) = open.last_mut() {
            let Some(entry) = folder.tree.entries().get(folder.next) else {
                open.pop();
                continue;
            };
            if entries.len() == usize::from(request.limit) {
                break;
            }
            if offset + entries.len() as u32 == MAX_ENTRIES {
                return Err(V3StoreError::LimitExceeded {
                    resource: "projection entries",
                    limit: MAX_ENTRIES.into(),
                });
            }
            let path = folder.child(entry)?;
            let target = entry.target().clone();
            entries.push(ProjectionEntry {
                path: RepoPath::parse(&path).map_err(|_| invalid())?,
                target: target.clone(),
                executable: entry.executable(),
                content_readable: false,
                writable: false,
            });
            folder.next += 1;
            if let TreeEntryTarget::Tree { tree_id } = target {
                let tree = self
                    .projection_tree(authority, &tree_id, &mut byte_count)
                    .await?;
                open.push(OpenFolder {
                    path,
                    tree,
                    next: 0,
                });
            }
        }
        let paths = entries.iter().map(|entry| &entry.path);
        let grants = self.path_grants(principal, authority, &step, paths).await?;
        for (entry, [read, write]) in entries.iter_mut().zip(grants) {
            // Directory metadata is structural; this is never a claim
            // that all descendants are readable or writable.
            entry.content_readable = read;
            entry.writable = read && write;
        }
        // A policy or membership change during traversal invalidates the page.
        let row = sqlx::query("SELECT current_policy_set_id,authorization_epoch FROM spaces WHERE space_id=$1 AND lifecycle_state='ready'")
            .bind(authority.space_id.as_str()).fetch_optional(self.pool()).await?
            .ok_or(V3StoreError::NotFound)?;
        if row.get::<String, _>("current_policy_set_id") != authority.policy_set_id.as_str()
            || row.get::<i64, _>("authorization_epoch")
                != i64_from_u64(authority.authorization_epoch)?
        {
            return Err(V3StoreError::AuthorizationEpochChanged);
        }
        require_allowed(
            self.authorizer()
                .authorize(&authority.check(principal, V3Action::ReadProjection))
                .await?,
        )?;
        let next_cursor = if open.is_empty() {
            None
        } else {
            Some(
                URL_SAFE_NO_PAD.encode(
                    serde_json::to_vec(&Cursor {
                        schema_version: ProjectionSchema::V1,
                        principal_id: principal.principal_id.clone(),
                        space_id: authority.space_id.clone(),
                        step_id: step.id().clone(),
                        root_tree_id: step.root_tree_id().clone(),
                        policy_set_id: authority.policy_set_id.clone(),
                        authorization_epoch: authority.authorization_epoch,
                        offset: offset + entries.len() as u32,
                        position: open.iter().map(|folder| folder.next).collect(),
                    })
                    .map_err(|_| invalid())?,
                ),
            )
        };
        Ok(ProjectionPage {
            schema_version: ProjectionSchema::V1,
            principal_id: principal.principal_id.clone(),
            space_id: authority.space_id.clone(),
            step_id: step.id().clone(),
            root_tree_id: step.root_tree_id().clone(),
            policy_set_id: authority.policy_set_id.clone(),
            authorization_epoch: authority.authorization_epoch,
            offset,
            entries,
            next_cursor,
        })
    }

    /// Whether each path of `step` may be read, and written.
    async fn path_grants(
        &self,
        principal: &PrincipalContext,
        authority: &SpaceAuthority,
        step: &Step,
        paths: impl Iterator<Item = &RepoPath>,
    ) -> V3StoreResult<Vec<[bool; 2]>> {
        let grants = [V3Action::ReadProjection, V3Action::ScopedPathWrite]
            .map(|action| authority.check(principal, action));
        let checks: Vec<_> = paths
            .flat_map(|path| {
                grants.each_ref().map(|check| {
                    check.at(AuthorizationTarget::ScopedPath {
                        space_id: authority.space_id.clone(),
                        base_step_id: step.id().clone(),
                        root_tree_id: step.root_tree_id().clone(),
                        repo_path: path.clone(),
                    })
                })
            })
            .collect();
        let decisions = self.authorizer().authorize_all(&checks).await?;
        Ok(decisions
            .chunks(2)
            .map(|pair| [pair[0].allowed, pair[1].allowed])
            .collect())
    }

    /// The folders at `position`, from the root to the deepest one.
    async fn open_folders(
        &self,
        authority: &SpaceAuthority,
        root: &TreeId,
        position: &[usize],
        bytes: &mut u64,
    ) -> V3StoreResult<Vec<OpenFolder>> {
        let mut open: Vec<OpenFolder> = Vec::with_capacity(position.len());
        for &next in position {
            let (path, tree_id) = match open.last() {
                None => (String::new(), root.clone()),
                // The entry before the next one is the folder open below.
                Some(parent) => {
                    let entry = parent.next.checked_sub(1);
                    let entry = entry.and_then(|index| parent.tree.entries().get(index));
                    let entry = entry.ok_or_else(invalid)?;
                    let tree_id = entry.target().tree_id().ok_or_else(invalid)?;
                    (parent.child(entry)?, tree_id.clone())
                }
            };
            let tree = self.projection_tree(authority, &tree_id, bytes).await?;
            open.push(OpenFolder { path, tree, next });
        }
        Ok(open)
    }

    async fn projection_tree(
        &self,
        authority: &SpaceAuthority,
        id: &TreeId,
        bytes: &mut u64,
    ) -> V3StoreResult<Tree> {
        let read = self.projection_metadata(authority, id.as_str(), ObjectKind::Tree, bytes);
        let tree: Tree =
            serde_json::from_slice(&read.await?).map_err(|_| V3StoreError::IdentityMismatch)?;
        if tree.id() != id {
            return Err(V3StoreError::IdentityMismatch);
        }
        Ok(tree)
    }

    async fn projection_metadata(
        &self,
        authority: &SpaceAuthority,
        id: &str,
        kind: ObjectKind,
        bytes: &mut u64,
    ) -> V3StoreResult<Vec<u8>> {
        let id = ObjectId::parse(id).map_err(|_| invalid())?;
        let descriptor = load_space_descriptor(self.pool(), &authority.space_id, &id).await?;
        if descriptor.kind != kind {
            return Err(V3StoreError::IdentityMismatch);
        }
        *bytes = bytes
            .checked_add(descriptor.canonical_byte_len)
            .ok_or_else(invalid)?;
        if *bytes > MAX_BYTES {
            return Err(V3StoreError::LimitExceeded {
                resource: "projection bytes",
                limit: MAX_BYTES,
            });
        }
        read_canonical_object(self.cas().as_ref(), &descriptor, MAX_BYTES).await
    }
}

fn decode_cursor(
    request: &ProjectionPageRequest,
    principal: &PrincipalContext,
    authority: &SpaceAuthority,
    step: &Step,
) -> V3StoreResult<Option<Cursor>> {
    let Some(encoded) = &request.cursor else {
        return Ok(None);
    };
    if encoded.len() > 4096 {
        return Err(invalid());
    }
    let cursor: Cursor =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?)
            .map_err(|_| invalid())?;
    if cursor.principal_id != principal.principal_id
        || cursor.space_id != authority.space_id
        || cursor.step_id != request.step_id
        || &cursor.root_tree_id != step.root_tree_id()
        || cursor.policy_set_id != authority.policy_set_id
        || cursor.authorization_epoch != authority.authorization_epoch
        || cursor.offset == 0
        || cursor.offset > MAX_ENTRIES
        || cursor.position.is_empty()
    {
        return Err(invalid());
    }
    Ok(Some(cursor))
}
