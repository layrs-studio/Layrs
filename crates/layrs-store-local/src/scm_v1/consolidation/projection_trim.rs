//! The removal of the cached checkout projections no Worktree or Room stands
//! on, as `git gc` keeps only the index.
use super::super::acquisition::{SHORT_WAIT, acquire_unless_busy};
use super::super::{NativeScmReader, NativeStoreOpen, open, projection_cache};
use layrs_core::scm::{RepositoryViewId, SpaceId, StepId, WorktreeId};
use layrs_store::scm::ScmReader;
use std::collections::BTreeSet;
use std::path::Path;

/// What trimming the projection cache did (`trim_projections`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectionTrim {
    /// The Store has no projection cache.
    NoCache,
    /// The Store stayed busy longer than the trim waits for it, or a
    /// Worktree transition is pending: nothing was removed.
    Skipped,
    /// `removed` cached projections were removed; `bases` are the Steps
    /// the Worktrees and Rooms stand on, by Space (their projections kept).
    Trimmed {
        removed: usize,
        bases: Vec<(SpaceId, StepId)>,
    },
}

/// Run once after a maintenance run's passes, under a shared Store session (no
/// RepositoryView moves meanwhile): the cache's newest sequence first, then the
/// Trees the Worktrees stand on, then the trim, which keeps what was written or
/// touched since and the complete projections kept deltas apply to
/// (`projection_cache::trim`). Best effort: a removed projection is read from
/// the Store when needed. The caller may then read the kept ones again
/// (`bases`): a consolidation retires the packs a cached projection names files
/// in.
pub fn trim_projections(root: impl AsRef<Path>) -> Result<ProjectionTrim, String> {
    let root = root.as_ref();
    let store = acquire_unless_busy("projection trim", SHORT_WAIT, || open(root));
    let Some(store) = store.map_err(|error| error.to_string())? else {
        return Ok(ProjectionTrim::Skipped);
    };
    let Some(through) = projection_cache::newest_seq(root) else {
        return Ok(ProjectionTrim::NoCache);
    };
    let Some(registered) = Registered::read(&store)? else {
        return Ok(ProjectionTrim::Skipped);
    };
    let reader = NativeScmReader::new(&store).map_err(text)?;
    let mut ground = Ground::default();
    for state in registered.states(&reader)? {
        ground.add(&reader, state)?;
    }
    let removed = projection_cache::trim(root, &ground.trees, through);
    drop(reader);
    drop(store);
    Ok(ProjectionTrim::Trimmed {
        removed,
        bases: ground.bases,
    })
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// The ids of the Store's Worktrees and of its Spaces with a current View.
struct Registered {
    worktrees: Vec<String>,
    spaces: Vec<String>,
}

/// A RepositoryView whose Worktrees stand on something: one of them, or all.
struct State {
    space: SpaceId,
    view: RepositoryViewId,
    only: Option<WorktreeId>,
}

impl Registered {
    /// `None` while a Worktree transition is pending.
    fn read(store: &NativeStoreOpen) -> Result<Option<Self>, String> {
        let connection = store.connection().map_err(text)?;
        let pending: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM recovery_journals WHERE state<>'completed')",
                [],
                |row| row.get(0),
            )
            .map_err(text)?;
        if pending {
            return Ok(None);
        }
        let ids = |sql: &str| -> rusqlite::Result<Vec<String>> {
            connection
                .prepare(sql)?
                .query_map([], |row| row.get(0))?
                .collect()
        };
        Ok(Some(Self {
            worktrees: ids("SELECT worktree_id FROM worktrees").map_err(text)?,
            spaces: ids("SELECT space_id FROM current_repository_views").map_err(text)?,
        }))
    }

    /// Each registered Worktree stands on the state its own active Operation's
    /// View gives it (a capture keeps the other Worktrees' states from its own
    /// View, so the Space's current View may hold an older one); the current
    /// Views' states are kept too. Most recent active Operation first: the
    /// caller may warm up the first bases only.
    fn states(self, reader: &NativeScmReader<'_>) -> Result<Vec<State>, String> {
        let mut active = Vec::new();
        for id in self.worktrees {
            let id = WorktreeId::parse(id).map_err(text)?;
            let Some(worktree) = reader.get_worktree(&id).map_err(text)? else {
                continue;
            };
            let operation = reader.get_operation(worktree.active_operation_id());
            let Some(operation) = operation.map_err(text)? else {
                continue;
            };
            let state = State {
                space: worktree.space_id().clone(),
                view: operation.resulting_view_id().clone(),
                only: Some(id),
            };
            active.push((operation.created_at().clone(), state));
        }
        active.sort_by(|left, right| right.0.cmp(&left.0));
        let mut states: Vec<State> = active.into_iter().map(|(_, state)| state).collect();
        for space in self.spaces {
            let space = SpaceId::parse(space).map_err(text)?;
            let current = reader.current_repository_view(&space).map_err(text)?;
            if let Some(view) = current.and_then(|current| current.view_id().cloned()) {
                states.push(State {
                    space,
                    view,
                    only: None,
                });
            }
        }
        Ok(states)
    }
}

/// What the Worktrees stand on.
#[derive(Default)]
struct Ground {
    /// Their base Steps' root Trees and their materialized Trees.
    trees: BTreeSet<String>,
    bases: Vec<(SpaceId, StepId)>,
}

impl Ground {
    fn add(&mut self, reader: &NativeScmReader<'_>, state: State) -> Result<(), String> {
        let State { space, view, only } = state;
        let Some(view) = reader.get_repository_view(&view).map_err(text)? else {
            return Ok(());
        };
        let worktrees = view.worktrees().iter();
        for worktree in worktrees.filter(|worktree| {
            only.as_ref()
                .is_none_or(|only| only == worktree.worktree_id())
        }) {
            let materialized = worktree.materialized_tree_id();
            self.trees.extend(materialized.map(ToString::to_string));
            let Some(base) = worktree.base_step_id() else {
                continue;
            };
            let Some(step) = reader.get_step(base).map_err(text)? else {
                continue;
            };
            self.trees.insert(step.root_tree_id().to_string());
            if !self.bases.iter().any(|(_, known)| known == base) {
                self.bases.push((space.clone(), base.clone()));
            }
        }
        Ok(())
    }
}
