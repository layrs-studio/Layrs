//! Exact-path history reads only authenticated, Space-admitted metadata.
use super::*;
use layrs_core::scm::{RepoPath, Step, StepId, Tree, TreeEntry, TreeId};
use layrs_sync::v3::ObjectKind;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct PathHistory<'a> {
    repo: &'a PgV3Repository,
    principal: &'a PrincipalContext,
    authority: &'a SpaceAuthority,
    path: &'a RepoPath,
    bytes: u64,
    reads: usize,
    entries: BTreeMap<StepId, Option<TreeEntry>>,
}
impl<'a> PathHistory<'a> {
    pub(super) fn byte_count(&self) -> u64 {
        self.bytes
    }
    pub(super) fn new(
        repo: &'a PgV3Repository,
        principal: &'a PrincipalContext,
        authority: &'a SpaceAuthority,
        path: &'a RepoPath,
    ) -> Self {
        Self {
            repo,
            principal,
            authority,
            path,
            bytes: 0,
            reads: 0,
            entries: BTreeMap::new(),
        }
    }
    /// Reads `ids`, all of one kind, once they and `prefix` are authorized.
    async fn read<T: serde::de::DeserializeOwned>(
        &mut self,
        prefix: Option<RepoPath>,
        kind: ObjectKind,
        ids: &[&str],
    ) -> V3StoreResult<Vec<T>> {
        self.reads += ids.len();
        if self.reads > 100_000 {
            return Err(V3StoreError::LimitExceeded {
                resource: "history path objects",
                limit: 100_000,
            });
        }
        let mut targets = super::history::history_objects(self.authority, ids)?;
        targets.extend(prefix.map(|repo_path| AuthorizationTarget::Path {
            space_id: self.authority.space_id.clone(),
            repo_path,
        }));
        self.repo
            .history_allowed(self.principal, self.authority, targets)
            .await?;
        let read = self.repo.read_history(self.authority, kind, ids).await?;
        self.bytes += read.iter().map(|(_, bytes)| bytes).sum::<u64>();
        if self.bytes > 64 * 1024 * 1024 {
            return Err(V3StoreError::LimitExceeded {
                resource: "history path bytes",
                limit: 64 * 1024 * 1024,
            });
        }
        Ok(read.into_iter().map(|(object, _)| object).collect())
    }
    /// Finds the entry of the path in each of `steps`, one level of all their
    /// Trees at a time: most Steps share most Trees.
    async fn find(&mut self, steps: Vec<&Step>) -> V3StoreResult<()> {
        let path = self.path.as_str();
        let depth = path.split('/').count();
        if depth > 128 {
            return Err(V3StoreError::LimitExceeded {
                resource: "history path depth",
                limit: 128,
            });
        }
        let mut found = Vec::with_capacity(steps.len());
        let mut below: Vec<_> = steps
            .into_iter()
            .map(|step| (step.id().clone(), step.root_tree_id().clone()))
            .collect();
        let ends = path.match_indices('/').map(|(end, _)| end);
        for ((level, part), end) in path.split('/').enumerate().zip(ends.chain([path.len()])) {
            let ids: BTreeSet<_> = below.iter().map(|(_, tree)| tree.clone()).collect();
            let prefix =
                RepoPath::parse(&path[..end]).map_err(|_| V3StoreError::IdentityMismatch)?;
            let names: Vec<_> = ids.iter().map(TreeId::as_str).collect();
            let trees: Vec<Tree> = self.read(Some(prefix), ObjectKind::Tree, &names).await?;
            if ids.iter().ne(trees.iter().map(Tree::id)) {
                return Err(V3StoreError::IdentityMismatch);
            }
            let entries: BTreeMap<_, _> = trees
                .iter()
                .map(|tree| {
                    let mut entries = tree.entries().iter();
                    (
                        tree.id(),
                        entries.find(|entry| entry.name().as_str() == part),
                    )
                })
                .collect();
            for (step, tree) in std::mem::take(&mut below) {
                let entry = entries[&tree];
                if level + 1 == depth {
                    found.push((step, entry.cloned()));
                } else if let Some(next) = entry.and_then(|entry| entry.target().tree_id()) {
                    below.push((step, next.clone()));
                } else {
                    found.push((step, None));
                }
            }
            if below.is_empty() {
                break;
            }
        }
        self.entries.extend(found);
        Ok(())
    }
    /// Whether `step` changed the path. `ahead` are Steps the page may reach.
    pub(super) async fn changed<'s>(
        &mut self,
        step: &'s Step,
        ahead: impl Iterator<Item = &'s Step>,
    ) -> V3StoreResult<bool> {
        let known = |id: &StepId| self.entries.contains_key(id);
        if !known(step.id()) || !step.parent_step_ids().iter().all(known) {
            let mut together: Vec<_> = std::iter::once(step).chain(ahead).collect();
            together.retain(|step| !known(step.id()));
            // A failure further back counts once the page reaches it.
            if self.find(together).await.is_err() {
                self.find(vec![step]).await?;
            }
        }
        let unknown: Vec<_> = step
            .parent_step_ids()
            .iter()
            .filter(|parent| !self.entries.contains_key(*parent))
            .collect();
        if !unknown.is_empty() {
            let ids: Vec<_> = unknown.iter().map(|id| id.as_str()).collect();
            let parents: Vec<Step> = self.read(None, ObjectKind::Step, &ids).await?;
            if unknown.into_iter().ne(parents.iter().map(Step::id)) {
                return Err(V3StoreError::IdentityMismatch);
            }
            self.find(parents.iter().collect()).await?;
        }
        let current = &self.entries[step.id()];
        Ok(match step.parent_step_ids() {
            [] => current.is_some(),
            parents => parents
                .iter()
                .any(|parent| current != &self.entries[parent]),
        })
    }
}
