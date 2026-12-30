//! What `undo` and `redo` go to, read from the Operations of a folder.
use super::{restore::HeldSessionGuard, NativeClientError, NativeWorkspace, Result};
use layrs_core::scm::{Operation, OperationId, OperationKind, WorktreeStatus};
use layrs_store::scm::ScmReader;
use layrs_store_local::scm_v1::NativeScmReader;

/// The summary of the capture that a command makes before it writes the folder.
/// The Operations of a project keep it: another text would hide them from `undo`.
pub(super) const CAPTURED_FIRST: &str = "Capture Worktree before an Operation";

/// The Operations whose View the next undo and the next redo show again.
pub(super) struct UndoTargets {
    pub undo: Option<OperationId>,
    pub redo: Option<OperationId>,
}

pub(super) fn is_captured_first(operation: &Operation) -> bool {
    operation.summary() == CAPTURED_FIRST
}

/// Operations as the undos and redos among them left them.
#[derive(Default)]
struct Timeline<'a> {
    /// Those in effect, the oldest first. The last one's View is shown.
    done: Vec<&'a Operation>,
    /// Those each undo took back, until other work follows.
    undone: Vec<Vec<&'a Operation>>,
    /// An undo or a redo went to an Operation that is not among them.
    incomplete: bool,
}

impl<'a> Timeline<'a> {
    fn new(oldest_first: impl Iterator<Item = &'a Operation>) -> Self {
        let mut timeline = Self::default();
        for operation in oldest_first {
            timeline.add(operation);
        }
        timeline
    }

    fn add(&mut self, operation: &'a Operation) {
        let shows = |other: &&Operation| other.resulting_view_id() == operation.resulting_view_id();
        match operation.kind() {
            OperationKind::Undo => {
                if let Some(target) = self.done.iter().rposition(shows) {
                    self.undone.push(self.done.split_off(target + 1));
                    return;
                }
                self.incomplete = true;
            }
            OperationKind::Redo => {
                let mut groups = self.undone.iter();
                if let Some(target) = groups.rposition(|group| group.last().is_some_and(shows)) {
                    let redone = self.undone.split_off(target);
                    self.done.extend(redone.into_iter().rev().flatten());
                    return;
                }
                self.incomplete |= self.done.iter().copied().all(is_captured_first);
            }
            _ => {}
        }
        // A redo that is refused after such a capture can be asked again.
        if !is_captured_first(operation) {
            self.undone.clear();
        }
        self.done.push(operation);
    }

    /// The last Operation that showed something else than now.
    fn before_last_work(&self) -> Option<&'a Operation> {
        let shown = self.done.last()?.resulting_view_id();
        let mut earlier = self.done.iter().rev();
        earlier
            .find(|operation| operation.resulting_view_id() != shown)
            .copied()
    }

    fn before_last_undo(&self) -> Option<&'a Operation> {
        self.undone.last()?.last().copied()
    }
}

impl NativeWorkspace {
    /// Reads as few of the last Operations as tell.
    pub(super) fn undo_targets(&self) -> Result<UndoTargets> {
        let _session = HeldSessionGuard::hold(self)?;
        let mut limit = 8;
        loop {
            let operations = self.operations(limit)?;
            let timeline = Timeline::new(operations.iter().rev());
            let undo = timeline.before_last_work();
            if operations.len() < limit || (undo.is_some() && !timeline.incomplete) {
                let undo = match undo {
                    Some(target) if self.held_files_after(target)? => Some(target.id().clone()),
                    _ => None,
                };
                let redo = timeline
                    .before_last_undo()
                    .map(|target| target.id().clone());
                return Ok(UndoTargets { undo, redo });
            }
            limit *= 8;
        }
    }

    /// Whether this folder had received its files: a Room's Operations go on
    /// from those of the folder it was made from.
    fn held_files_after(&self, operation: &Operation) -> Result<bool> {
        let store = self.session_store()?;
        let view = NativeScmReader::new(&store)?
            .get_repository_view(operation.resulting_view_id())?
            .ok_or(NativeClientError::Missing("earlier View"))?;
        let own = view.worktree(self.worktree_id());
        Ok(own.is_some_and(|own| own.status() != WorktreeStatus::Stale))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use layrs_core::scm::{Metadata, RepositoryViewId, SpaceId, Timestamp};

    fn operation(
        at: usize,
        kind: OperationKind,
        summary: &str,
        view: &RepositoryViewId,
    ) -> Operation {
        Operation::new(
            OperationId::parse(format!("operation:{at}")).unwrap(),
            SpaceId::parse("space:test").unwrap(),
            vec![],
            view.clone(),
            kind,
            summary,
            vec![],
            None,
            None,
            Timestamp::parse("2027-01-01T00:00:00Z").unwrap(),
            Metadata::empty(),
        )
        .unwrap()
    }

    /// Every short run of works (among three Views, so that some come back),
    /// undos and redos moves along one line of Views, as in any editor. The edits
    /// that a command captured first take their place on it.
    #[test]
    fn undos_and_redos_move_along_one_line_of_views() {
        let views = ["a", "b", "c"]
            .map(|digit| RepositoryViewId::parse(format!("blake3:{}", digit.repeat(64))).unwrap());
        let view = |target: Option<&Operation>| target.map(|o| o.resulting_view_id().clone());
        for run in 0..6_usize.pow(7) {
            let mut operations = vec![operation(0, OperationKind::Initialize, "test", &views[0])];
            let (mut line, mut at) = (vec![&views[0]], 0);
            for place in 0..7 {
                let step = run / 6_usize.pow(place) % 6;
                let mut summary = "test";
                let kind = match step {
                    3 if at > 0 => {
                        at -= 1;
                        OperationKind::Undo
                    }
                    4 if at + 1 < line.len() => {
                        at += 1;
                        OperationKind::Redo
                    }
                    0..3 => {
                        line.truncate(at + 1);
                        if line[at] != &views[step] {
                            line.push(&views[step]);
                            at += 1;
                        }
                        OperationKind::CaptureWorktree
                    }
                    5 if !line[at..].iter().take(2).any(|view| *view == &views[2]) => {
                        at += 1;
                        line.insert(at, &views[2]);
                        summary = CAPTURED_FIRST;
                        OperationKind::CaptureWorktree
                    }
                    _ => continue,
                };
                operations.push(operation(operations.len(), kind, summary, line[at]));
            }
            let earlier = at.checked_sub(1).map(|before| line[before].clone());
            let later = line.get(at + 1).map(|view| (*view).clone());
            for first in 0..operations.len() {
                let timeline = Timeline::new(operations[first..].iter());
                let undo = timeline.before_last_work();
                if first == 0 || (undo.is_some() && !timeline.incomplete) {
                    assert_eq!(view(undo), earlier, "{first} {operations:?}");
                    assert_eq!(view(timeline.before_last_undo()), later, "{operations:?}");
                }
            }
        }
    }

    /// What another command records once the target is chosen is not taken back
    /// with the work before it.
    #[test]
    fn an_undo_goes_back_from_the_state_it_was_chosen_in() {
        let root = std::env::temp_dir().join(format!("layrs-undo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let workspace = NativeWorkspace::initialize(&root, "Undo").unwrap();
        let file = root.join("file");
        let work = |text: &str| {
            std::fs::write(&file, text).unwrap();
            workspace.capture().unwrap();
        };
        work("one");
        work("two");
        let shown = workspace.state().unwrap();
        let target = workspace.undo_targets().unwrap().undo.unwrap();
        work("of another command");
        let stale = workspace.go_to(&shown, &target, OperationKind::Undo);
        assert!(matches!(stale, Err(NativeClientError::StaleCapture)));
        workspace.undo().unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
        drop(workspace);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
