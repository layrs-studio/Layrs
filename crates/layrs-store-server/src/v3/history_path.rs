//! Exact-path history reads only authenticated, Space-admitted metadata.
use super::history::{AHEAD_BYTES, PAGE_BYTES};
use super::*;
use layrs_core::scm::{RepoPath, Step, StepId, Tree, TreeEntry, TreeId};
use layrs_sync::v3::ObjectKind;
use std::collections::{BTreeMap, BTreeSet};

/// Objects and their canonical bytes: read, or that may still be.
#[derive(Clone, Copy, Default)]
struct Reads {
    objects: usize,
    bytes: u64,
}
impl Reads {
    fn add(&mut self, more: Reads) {
        self.objects += more.objects;
        self.bytes += more.bytes;
    }
    fn take(&mut self, spent: Reads) -> V3StoreResult<()> {
        let left = self.objects.checked_sub(spent.objects);
        self.objects = left.ok_or(V3StoreError::LimitExceeded {
            resource: "history path objects",
            limit: PAGE_OBJECTS as u64,
        })?;
        let left = self.bytes.checked_sub(spent.bytes);
        self.bytes = left.ok_or(V3StoreError::LimitExceeded {
            resource: "history path bytes",
            limit: PAGE_BYTES,
        })?;
        Ok(())
    }
}
const PAGE_OBJECTS: usize = 100_000;
/// The entry of the path in a Step, and what finding it read.
type Found = (StepId, Option<TreeEntry>, Reads);

pub(super) struct PathHistory<'a> {
    repo: &'a PgV3Repository,
    principal: &'a PrincipalContext,
    authority: &'a SpaceAuthority,
    path: &'a RepoPath,
    /// What the page may still read.
    page: Reads,
    /// The same for Steps the page has not reached, until one read fails.
    ahead: Option<Reads>,
    /// What those Steps cost: the page pays it when it reaches them.
    owed: BTreeMap<StepId, Reads>,
    entries: BTreeMap<StepId, Option<TreeEntry>>,
}
impl<'a> PathHistory<'a> {
    pub(super) fn byte_count(&self) -> u64 {
        PAGE_BYTES - self.page.bytes
    }
    pub(super) fn new(
        repo: &'a PgV3Repository,
        principal: &'a PrincipalContext,
        authority: &'a SpaceAuthority,
        path: &'a RepoPath,
    ) -> Self {
        let reads = |bytes| Reads {
            objects: PAGE_OBJECTS,
            bytes,
        };
        Self {
            repo,
            principal,
            authority,
            path,
            page: reads(PAGE_BYTES),
            ahead: Some(reads(AHEAD_BYTES)),
            owed: BTreeMap::new(),
            entries: BTreeMap::new(),
        }
    }
    /// Reads `ids`, all of one kind, once `room` holds them and they and
    /// `prefix` are authorized.
    async fn read<T: serde::de::DeserializeOwned>(
        &self,
        room: &mut Reads,
        prefix: Option<RepoPath>,
        kind: ObjectKind,
        ids: &[&str],
    ) -> V3StoreResult<Vec<(T, u64)>> {
        room.take(Reads {
            objects: ids.len(),
            bytes: 0,
        })?;
        let mut targets = super::history::history_objects(self.authority, ids)?;
        targets.extend(prefix.map(|repo_path| AuthorizationTarget::Path {
            space_id: self.authority.space_id.clone(),
            repo_path,
        }));
        self.repo
            .history_allowed(self.principal, self.authority, targets)
            .await?;
        self.repo
            .read_history(self.authority, kind, ids, &mut room.bytes)
            .await
    }
    /// Finds the entry of the path in each of `steps`, one level of all their
    /// Trees at a time: most Steps share most Trees.
    async fn find(&self, room: &mut Reads, steps: Vec<&Step>) -> V3StoreResult<Vec<Found>> {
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
            .map(|step| {
                let root = step.root_tree_id().clone();
                (step.id().clone(), root, Reads::default())
            })
            .collect();
        let ends = path.match_indices('/').map(|(end, _)| end);
        for ((level, part), end) in path.split('/').enumerate().zip(ends.chain([path.len()])) {
            let ids: BTreeSet<_> = below.iter().map(|(_, tree, _)| tree.clone()).collect();
            let prefix =
                RepoPath::parse(&path[..end]).map_err(|_| V3StoreError::IdentityMismatch)?;
            let names: Vec<_> = ids.iter().map(TreeId::as_str).collect();
            let trees: Vec<(Tree, u64)> = self
                .read(room, Some(prefix), ObjectKind::Tree, &names)
                .await?;
            if ids.iter().ne(trees.iter().map(|(tree, _)| tree.id())) {
                return Err(V3StoreError::IdentityMismatch);
            }
            let mut entries: BTreeMap<_, _> = trees
                .iter()
                .map(|(tree, bytes)| {
                    let mut entries = tree.entries().iter();
                    let entry = entries.find(|entry| entry.name().as_str() == part);
                    let spent = Reads {
                        objects: 1,
                        bytes: *bytes,
                    };
                    (tree.id(), (entry, spent))
                })
                .collect();
            for (step, tree, mut spent) in std::mem::take(&mut below) {
                let (entry, read) = entries.get_mut(&tree).expect("read above");
                // The first Step that names a Tree bears it.
                spent.add(std::mem::take(read));
                if level + 1 == depth {
                    found.push((step, entry.cloned(), spent));
                } else if let Some(next) = entry.and_then(|entry| entry.target().tree_id()) {
                    below.push((step, next.clone(), spent));
                } else {
                    found.push((step, None, spent));
                }
            }
            if below.is_empty() {
                break;
            }
        }
        Ok(found)
    }
    /// Finds the entries of `steps` at the expense of the page.
    async fn reach(&mut self, steps: Vec<&Step>) -> V3StoreResult<()> {
        let mut room = self.page;
        let found = self.find(&mut room, steps).await?;
        self.page = room;
        let entries = found.into_iter().map(|(step, entry, _)| (step, entry));
        self.entries.extend(entries);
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
            if let (Some(mut room), false) = (self.ahead, together.is_empty()) {
                // A failure further back counts once the page reaches it.
                let found = self.find(&mut room, together).await.ok();
                self.ahead = found.is_some().then_some(room);
                for (step, entry, spent) in found.into_iter().flatten() {
                    self.owed.insert(step.clone(), spent);
                    self.entries.insert(step, entry);
                }
            }
        }
        if !self.entries.contains_key(step.id()) {
            self.reach(vec![step]).await?;
        }
        let unknown: Vec<_> = step
            .parent_step_ids()
            .iter()
            .filter(|parent| !self.entries.contains_key(*parent))
            .collect();
        if !unknown.is_empty() {
            let ids: Vec<_> = unknown.iter().map(|id| id.as_str()).collect();
            let mut room = self.page;
            let parents: Vec<(Step, u64)> =
                self.read(&mut room, None, ObjectKind::Step, &ids).await?;
            self.page = room;
            if unknown
                .into_iter()
                .ne(parents.iter().map(|(step, _)| step.id()))
            {
                return Err(V3StoreError::IdentityMismatch);
            }
            self.reach(parents.iter().map(|(step, _)| step).collect())
                .await?;
        }
        for reached in std::iter::once(step.id()).chain(step.parent_step_ids()) {
            if let Some(spent) = self.owed.remove(reached) {
                self.page.take(spent)?;
                if let Some(ahead) = &mut self.ahead {
                    ahead.add(spent);
                }
            }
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
