use super::{
    references::{admitted_step, base_step},
    tree_projection::TreeProjector,
    NativeClientError, NativeWorkspace, Result,
};
use layrs_core::scm::StepId;
pub use layrs_core::scm::{NativeDiffLine, NativeFileChange};
use layrs_store::scm::ScmReader;
use layrs_store_local::scm_v1::{
    checkout::{
        CheckoutContent, CheckoutEntry, CheckoutProjectionContent, CheckoutProjectionEntry,
        CheckoutReader,
    },
    NativeScmReader,
};

/// A resolved change index, the base Step's root Tree, and whether the
/// index is bound to the base projection.
type IndexedBase = (
    layrs_store_local::scm_v1::change_index::ChangeIndex,
    layrs_core::scm::TreeId,
    bool,
);

/// What `NativeWorkspace::status_report` observed.
pub struct StatusReport {
    pub needs_repair: bool,
    /// `None` when a repair is pending (the folder was not compared).
    pub dirty: Option<bool>,
    pub state: super::WorkspaceState,
}

/// A folder observed different from its base, not described yet: the entries
/// that differ.
pub(super) struct ChangedFolder {
    base: super::CaptureBase,
    step: StepId,
    checkout: CheckoutReader,
    before: Vec<CheckoutProjectionEntry>,
    after: Vec<CheckoutProjectionEntry>,
}

impl ChangedFolder {
    /// What decides the whole description, without reading any content: the
    /// changed files by content id, and whether their text is included.
    pub(super) fn summary(&self) -> (Vec<NativeFileChange>, bool) {
        (
            diff_projection_entries(&self.before, &self.after),
            text_is_shown(&self.before, &self.after),
        )
    }
}

impl NativeWorkspace {
    pub fn working_diff(&self) -> Result<Vec<NativeFileChange>> {
        self.working_diff_with(true)
    }

    /// `trust_index: false` reads every file (ADR 0025 `--full`).
    pub fn working_diff_with(&self, trust_index: bool) -> Result<Vec<NativeFileChange>> {
        self.retry(|| match self.changed_folder(trust_index)? {
            Some(folder) => self.describe_changes(&folder),
            None => Ok(vec![]),
        })
    }

    /// Whether the folder differs from its base, from the projection
    /// comparison alone (no diff text, no extra content read).
    pub(super) fn working_tree_changed(&self) -> Result<bool> {
        self.retry(|| Ok(self.changed_folder(true)?.is_some()))
    }

    /// Everything `layrs status` reports, reading the Store in one session
    /// before the folder scan: whether a repair is pending, else whether the
    /// folder changed, and the Workspace state. Like git, it does not read the
    /// base again after the scan, so a status racing a merge may report what
    /// the merge was writing. Nothing may act on it: every write checks its
    /// own base, and so does `is_dirty`.
    pub fn status_report(&self, trust_index: bool) -> Result<StatusReport> {
        let store = self.open_store()?;
        let state = self.state_with(&store)?;
        self.status_report_in(store, state, trust_index)
    }

    /// `status_report` continuing a shared session in which `state` was
    /// read (`open_session`). The session is released before the folder is
    /// read (hashing a changed file can take long, and writers would wait).
    pub fn status_report_in(
        &self,
        store: layrs_store_local::scm_v1::NativeStoreOpen,
        state: super::WorkspaceState,
        trust_index: bool,
    ) -> Result<StatusReport> {
        if trust_index {
            if let Some(view) = layrs_store_local::scm_v1::status_view::StatusView::load(
                self.store_root(),
                self.worktree_id().as_str(),
            ) {
                if layrs_store_local::scm_v1::materialize::recovery_pending(
                    &store,
                    self.worktree_id(),
                )? {
                    drop(store);
                    return self.status_beside_a_write(state, trust_index);
                }
                // A view without a Step is bound to its root Tree.
                let step = base_step(&state)?;
                let bound = match view.step() {
                    Some(bound) => bound == step.as_str(),
                    None => NativeScmReader::new(&store)?
                        .get_step(&step)?
                        .is_some_and(|read| read.root_tree_id().as_str() == view.tree()),
                };
                if bound {
                    // Released before the folder is read, as below.
                    drop(store);
                    let checkout = CheckoutReader::open(
                        state.worktree.checkout_root(),
                        Some(state.worktree.filesystem_identity()),
                    )?;
                    use layrs_store_local::scm_v1::status_view::Verdict;
                    let dirty = match view.verdict(&checkout)? {
                        Verdict::Clean => Some(false),
                        Verdict::Changed => Some(true),
                        Verdict::Unknown => None,
                    };
                    if let Some(dirty) = dirty {
                        layrs_store_local::perf::count("status_view.decided", 1);
                        return Ok(StatusReport {
                            needs_repair: false,
                            dirty: Some(dirty),
                            state,
                        });
                    }
                    // Not a clear case: the full comparison, in a session of
                    // its own.
                    layrs_store_local::perf::count("status_view.unknown", 1);
                    let store = self.open_store()?;
                    let state = self.state_with(&store)?;
                    return self.status_report_full(store, state, trust_index);
                }
                return self.status_report_full(store, state, trust_index);
            }
        }
        self.status_report_full(store, state, trust_index)
    }

    /// The status after a write to the folder that had not ended in `state`, or
    /// that this one is to be recovered.
    fn status_beside_a_write(
        &self,
        state: super::WorkspaceState,
        trust_index: bool,
    ) -> Result<StatusReport> {
        if !self.needs_repair()? {
            return self.status_report(trust_index);
        }
        Ok(StatusReport {
            needs_repair: true,
            dirty: None,
            state,
        })
    }

    /// `status_report_in` without the status view.
    fn status_report_full(
        &self,
        store: layrs_store_local::scm_v1::NativeStoreOpen,
        state: super::WorkspaceState,
        trust_index: bool,
    ) -> Result<StatusReport> {
        let span = layrs_store_local::perf::span("status.session");
        if layrs_store_local::scm_v1::materialize::recovery_pending(&store, self.worktree_id())? {
            drop(store);
            return self.status_beside_a_write(state, trust_index);
        }
        // The change index is a file of its own: decoded on another thread
        // while this one reads the Store.
        let ((base, step, before), index) = std::thread::scope(|scope| {
            let loading = trust_index.then(|| scope.spawn(|| self.load_change_index()));
            let read = (|| -> Result<_> {
                let base = self
                    .client()
                    .capture_base_with(&store, self.worktree_id())?;
                let step = base_step(&state)?;
                let before = self.read_step_projection_with(&store, state.space.id(), &step)?;
                Ok((base, step, before))
            })();
            let index = loading.and_then(|loading| loading.join().ok().flatten());
            read.map(|read| (read, index))
        })?;
        let indexed = self.resolved_change_index(&store, trust_index, &step, &before, index)?;
        drop(store);
        drop(span);
        let changed =
            self.changed_folder_from(trust_index, base, &state, before, indexed, Recheck::No)?;
        Ok(StatusReport {
            needs_repair: false,
            dirty: Some(changed.is_some()),
            state,
        })
    }

    /// The folder compared with its base; `None` when they are equal.
    pub(super) fn changed_folder(&self, trust_index: bool) -> Result<Option<ChangedFolder>> {
        let span = layrs_store_local::perf::span("dirty.base_state");
        let (base, state, before, indexed) = {
            let store = self.session_store()?;
            let base = self
                .client()
                .capture_base_with(&store, self.worktree_id())?;
            let state = self.state_with(&store)?;
            let step = base_step(&state)?;
            let before = self.read_step_projection_with(&store, state.space.id(), &step)?;
            let index = if trust_index {
                self.load_change_index()
            } else {
                None
            };
            let indexed = self.resolved_change_index(&store, trust_index, &step, &before, index)?;
            (base, state, before, indexed)
        };
        drop(span);
        // No Store lock is held while the folder is read.
        self.release_session();
        self.changed_folder_from(trust_index, base, &state, before, indexed, Recheck::Base)
    }

    /// The Worktree's change index as its file holds it (`None` when it is
    /// not enabled or cannot be read).
    fn load_change_index(&self) -> Option<layrs_store_local::scm_v1::change_index::ChangeIndex> {
        layrs_store_local::scm_v1::change_index::ChangeIndex::load(
            self.store_root(),
            self.worktree_id(),
        )
    }

    /// The Worktree's change index (`loaded`) with its bound projection
    /// supplied, the base Step's root Tree, and whether the index is bound to
    /// the base projection; `None` when the index is not trusted (`--full`) or
    /// not enabled.
    fn resolved_change_index(
        &self,
        store: &layrs_store_local::scm_v1::NativeStoreOpen,
        trust_index: bool,
        step: &StepId,
        before: &[CheckoutProjectionEntry],
        loaded: Option<layrs_store_local::scm_v1::change_index::ChangeIndex>,
    ) -> Result<Option<IndexedBase>> {
        if !trust_index {
            return Ok(None);
        }
        let span = layrs_store_local::perf::span("status.tracked_index");
        let Some(mut index) = loaded else {
            return Ok(None);
        };
        let root = NativeScmReader::new(store)?
            .get_step(step)?
            .ok_or(NativeClientError::Missing("base Step"))?
            .root_tree_id()
            .clone();
        let bound = self.resolve_change_index(Some(store), &mut index, before, None);
        drop(span);
        Ok(Some((index, root, bound)))
    }

    fn changed_folder_from(
        &self,
        trust_index: bool,
        base: super::CaptureBase,
        state: &super::WorkspaceState,
        before: Vec<CheckoutProjectionEntry>,
        indexed: Option<IndexedBase>,
        recheck: Recheck,
    ) -> Result<Option<ChangedFolder>> {
        let checkout = CheckoutReader::open(
            state.worktree.checkout_root(),
            Some(state.worktree.filesystem_identity()),
        )?;
        let limits = super::SnapshotLimits::streaming().into();
        let span = layrs_store_local::perf::span("status.tracked");
        let tracked: std::collections::BTreeSet<String> =
            before.iter().map(|e| e.path.clone()).collect();
        drop(span);
        // A clean checkout (equal to its base) is accepted after one pass. A
        // Worktree with a change index (ADR 0025) reads only the files whose
        // listing changed; this read-only view never records new entries
        // (their content is not admitted to the Store).
        debug_assert!(trust_index || indexed.is_none());
        let after = match &indexed {
            Some((index, root, bound)) => {
                // `status` only answers whether the folder changed, and no
                // write depends on it: a file the base lacks, or whose length
                // differs from the base's, has changed without being read
                // (git compares sizes before hashing too), and once one has,
                // no other file needs reading. Such a file stands in the
                // observation with its listed length; nothing is recorded
                // from it (only hashed files refresh the index).
                let decide_only = recheck == Recheck::No;
                let changed = std::sync::atomic::AtomicBool::new(false);
                let base_lengths: std::collections::HashMap<&str, Option<u64>> = if decide_only {
                    before
                        .iter()
                        .map(|entry| {
                            let length = match &entry.content {
                                CheckoutProjectionContent::File { byte_length, .. } => {
                                    Some(*byte_length)
                                }
                                _ => None,
                            };
                            (entry.path.as_str(), length)
                        })
                        .collect()
                } else {
                    std::collections::HashMap::new()
                };
                let stand_in = layrs_core::scm::FileId::from_bytes(&[]);
                let trust = |path: &str, listed: &std::fs::Metadata| {
                    let trusted = super::filesystem::trusted_file(index, path, listed);
                    if trusted.is_some() || !decide_only {
                        return trusted;
                    }
                    let same_length =
                        base_lengths.get(path).copied().flatten() == Some(listed.len());
                    if same_length && !changed.load(std::sync::atomic::Ordering::Relaxed) {
                        return None;
                    }
                    changed.store(true, std::sync::atomic::Ordering::Relaxed);
                    layrs_store_local::perf::count("status.decided_unread", 1);
                    Some(layrs_store_local::scm_v1::checkout::TrustedFile {
                        file_id: stand_in.clone(),
                        length: listed.len(),
                        executable: false,
                    })
                };
                // Taken before the listing: no hashed content is credited
                // later than the metadata observed for it.
                let verified_at = layrs_store_local::scm_v1::change_index::now();
                // Read-only: one pass, as git status.
                let captured =
                    checkout.observe_streaming_trusting(limits, &tracked, Some(&before), &trust)?;
                refresh_racy_entries(
                    self.store_root(),
                    index,
                    &captured,
                    verified_at,
                    (root, before.as_slice()),
                    *bound,
                    base_step(state).ok().as_ref(),
                );
                captured.entries
            }
            None => {
                checkout
                    .capture_streaming_expecting(
                        limits,
                        &tracked,
                        Some(&before),
                        &mut |_| Ok(()),
                        &mut || Ok(()),
                    )?
                    .0
            }
        };
        let span = layrs_store_local::perf::span("status.recheck_compare");
        if recheck == Recheck::Base && self.client().capture_base(self.worktree_id())? != base {
            return Err(NativeClientError::StaleCapture);
        }
        if before == after {
            return Ok(None);
        }
        drop(span);
        let (before, after) = differing(&before, &after);
        Ok(Some(ChangedFolder {
            base,
            step: base_step(state)?,
            checkout,
            before,
            after,
        }))
    }

    pub(super) fn describe_changes(&self, folder: &ChangedFolder) -> Result<Vec<NativeFileChange>> {
        let ChangedFolder { before, after, .. } = folder;
        if !text_is_shown(before, after) {
            return Ok(diff_projection_entries(before, after));
        }
        let changed = paths(before, after);
        let old = self.read_step_files_selected(&folder.step, &changed)?;
        // Current bytes of the changed paths only, each proven equal to
        // the projection just observed (otherwise the folder moved on).
        let current = read_files(folder.checkout.root(), after)?;
        if self.client().capture_base(self.worktree_id())? != folder.base {
            return Err(NativeClientError::StaleCapture);
        }
        Ok(diff_entries(&old, &current))
    }

    pub fn step_diff(
        &self,
        step: &StepId,
        parent: Option<&StepId>,
    ) -> Result<Vec<NativeFileChange>> {
        let store = self.session_store()?;
        let state = self.state_with(&store)?;
        let space = state.space.id();
        let reader = NativeScmReader::new(&store)?;
        let after = admitted_step(&reader, space, step)?;
        let parents = after.parent_step_ids();
        let selected = match parent {
            Some(parent) if parents.contains(parent) => Some(parent),
            Some(_) => {
                return Err(NativeClientError::InvalidState(
                    "selected base is not a Step parent",
                ));
            }
            None => match parents {
                [] => None,
                [single] => Some(single),
                _ => {
                    return Err(NativeClientError::InvalidState(
                        "merge Step diff requires explicit parent",
                    ));
                }
            },
        };
        let before = selected
            .map(|parent| admitted_step(&reader, space, parent))
            .transpose()?;
        let [before, after] = TreeProjector::new(&reader).differences(
            before.as_ref().map(|step| step.root_tree_id()),
            after.root_tree_id(),
        )?;
        if !text_is_shown(&before, &after) {
            return Ok(diff_projection_entries(&before, &after));
        }
        let changed = paths(&before, &after);
        let files = |step| self.read_step_files_with(&store, space, step, &changed);
        let old = selected.map(files).transpose()?.unwrap_or_default();
        Ok(diff_entries(&old, &files(step)?))
    }
}

/// What differs between two checkouts, both sorted by path: the entry of each
/// at a path where the other holds something else, or nothing.
pub(super) fn changes<'a>(
    before: &'a [CheckoutProjectionEntry],
    after: &'a [CheckoutProjectionEntry],
) -> impl Iterator<
    Item = (
        Option<&'a CheckoutProjectionEntry>,
        Option<&'a CheckoutProjectionEntry>,
    ),
> {
    use std::cmp::Ordering;
    debug_assert!(before.is_sorted_by(|x, y| x.path < y.path));
    debug_assert!(after.is_sorted_by(|x, y| x.path < y.path));
    let (mut old, mut new) = (before.iter().peekable(), after.iter().peekable());
    std::iter::from_fn(move || loop {
        let order = match (old.peek(), new.peek()) {
            (Some(old), Some(new)) => old.path.cmp(&new.path),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => return None,
        };
        let left = old.next_if(|_| order.is_le());
        let right = new.next_if(|_| order.is_ge());
        if left != right {
            return Some((left, right));
        }
    })
}

/// The entries of two checkouts that the other does not hold as they are:
/// only they make a difference, so only they are read.
pub(super) fn differing(
    before: &[CheckoutProjectionEntry],
    after: &[CheckoutProjectionEntry],
) -> (Vec<CheckoutProjectionEntry>, Vec<CheckoutProjectionEntry>) {
    let (mut removed, mut added) = (Vec::new(), Vec::new());
    for (old, new) in changes(before, after) {
        removed.extend(old.cloned());
        added.extend(new.cloned());
    }
    (removed, added)
}

fn paths(
    before: &[CheckoutProjectionEntry],
    after: &[CheckoutProjectionEntry],
) -> std::collections::BTreeSet<String> {
    before
        .iter()
        .chain(after)
        .map(|entry| entry.path.clone())
        .collect()
}

/// The files of `entries` in the checkout, each verified against its observed
/// entry (content id, length, link target).
fn read_files(
    root: &std::path::Path,
    entries: &[CheckoutProjectionEntry],
) -> Result<Vec<CheckoutEntry>> {
    let mut current = Vec::new();
    for entry in entries {
        let full = entry
            .path
            .split('/')
            .fold(root.to_path_buf(), |full, part| full.join(part));
        let content = match &entry.content {
            CheckoutProjectionContent::File {
                file_id,
                byte_length,
                executable,
            } => {
                let bytes = std::fs::read(&full)?;
                if bytes.len() as u64 != *byte_length
                    || &layrs_core::scm::FileId::from_bytes(&bytes) != file_id
                {
                    return Err(NativeClientError::StaleCapture);
                }
                CheckoutContent::File {
                    bytes,
                    executable: *executable,
                }
            }
            CheckoutProjectionContent::Symlink { target } => {
                let link = std::fs::read_link(&full)?;
                if link.to_str() != Some(target.as_str()) {
                    return Err(NativeClientError::StaleCapture);
                }
                CheckoutContent::Symlink {
                    target: target.clone(),
                }
            }
        };
        current.push(CheckoutEntry {
            path: entry.path.clone(),
            content,
        });
    }
    Ok(current)
}

/// Whether entries that differ are few enough to read them and show their text.
pub(super) fn text_is_shown(
    before: &[CheckoutProjectionEntry],
    after: &[CheckoutProjectionEntry],
) -> bool {
    before
        .iter()
        .chain(after)
        .try_fold(0u64, |total, entry| {
            let length = match &entry.content {
                CheckoutProjectionContent::File { byte_length, .. } => *byte_length,
                CheckoutProjectionContent::Symlink { target } => target.len() as u64,
            };
            total
                .checked_add(length)
                .filter(|total| *total <= 8 * 1024 * 1024)
        })
        .is_some()
}

/// Content classification is deliberately omitted along with text for metadata
/// summaries. `binary=false,text_omitted=true` never promises an UTF-8 preview.
pub(super) fn diff_projection_entries(
    before: &[CheckoutProjectionEntry],
    after: &[CheckoutProjectionEntry],
) -> Vec<NativeFileChange> {
    use std::collections::{BTreeMap, BTreeSet};
    let before: BTreeMap<_, _> = before
        .iter()
        .map(|e| (e.path.as_str(), &e.content))
        .collect();
    let after: BTreeMap<_, _> = after
        .iter()
        .map(|e| (e.path.as_str(), &e.content))
        .collect();
    let paths: BTreeSet<_> = before.keys().chain(after.keys()).copied().collect();
    let length = |value: Option<&&CheckoutProjectionContent>| {
        value.map(|v| match v {
            CheckoutProjectionContent::File { byte_length, .. } => *byte_length as usize,
            CheckoutProjectionContent::Symlink { target } => target.len(),
        })
    };
    let digest = |value: Option<&&CheckoutProjectionContent>| {
        value.map(|v| match v {
            CheckoutProjectionContent::File { file_id, .. } => file_id.to_string(),
            CheckoutProjectionContent::Symlink { target } => {
                format!("symlink:{}", blake3::hash(target.as_bytes()).to_hex())
            }
        })
    };
    let executable = |value: Option<&&CheckoutProjectionContent>| {
        matches!(
            value,
            Some(CheckoutProjectionContent::File {
                executable: true,
                ..
            })
        )
    };
    paths
        .into_iter()
        .filter_map(|path| {
            let old = before.get(path);
            let new = after.get(path);
            if old == new {
                return None;
            }
            Some(NativeFileChange {
                path: path.into(),
                status: if old.is_none() {
                    "added"
                } else if new.is_none() {
                    "deleted"
                } else {
                    "modified"
                },
                before_bytes: length(old),
                after_bytes: length(new),
                before_digest: digest(old),
                after_digest: digest(new),
                executable_changed: executable(old) != executable(new),
                binary: false,
                text_diff: None,
                text_omitted: true,
            })
        })
        .collect()
}

pub(super) fn diff_entries(
    before: &[CheckoutEntry],
    after: &[CheckoutEntry],
) -> Vec<NativeFileChange> {
    fn entries(input: &[CheckoutEntry]) -> Vec<layrs_core::scm::DiffEntry<'_>> {
        input
            .iter()
            .map(|entry| layrs_core::scm::DiffEntry {
                path: &entry.path,
                content: match &entry.content {
                    CheckoutContent::File { bytes, executable } => {
                        layrs_core::scm::DiffContent::File {
                            bytes,
                            executable: *executable,
                        }
                    }
                    CheckoutContent::Symlink { target } => {
                        layrs_core::scm::DiffContent::Symlink { target }
                    }
                },
            })
            .collect()
    }
    layrs_core::scm::diff_entries(&entries(before), &entries(after))
}

/// Like git's index refresh during `status`: an entry read again only because
/// its listing was too close to its proof ("racy") and whose bytes still hash
/// to the recorded FileId under the same listing metadata gets a new proof
/// time, so later commands trust it without reading it. Only existing
/// entries for already admitted content are refreshed; nothing new is
/// recorded. Best effort (a cache).
///
/// An index bound to another projection than the base's (after a
/// materialization, or a crash before a capture saved it) is bound again to
/// the base's, so the next command needs no other projection.
fn refresh_racy_entries(
    store_root: &std::path::Path,
    index: &layrs_store_local::scm_v1::change_index::ChangeIndex,
    captured: &layrs_store_local::scm_v1::checkout::TrustedCapture,
    verified_at: i64,
    (root, base): (&layrs_core::scm::TreeId, &[CheckoutProjectionEntry]),
    bound: bool,
    base_step: Option<&StepId>,
) {
    use layrs_store_local::scm_v1::change_index::StatKey;
    if captured.hashed.is_empty() && bound {
        return;
    }
    let contents: std::collections::BTreeMap<&str, &CheckoutProjectionContent> = captured
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), &entry.content))
        .collect();
    let mut refreshed = index.clone();
    let mut changed = false;
    for (path, listed) in &captured.hashed {
        let (Some(old), Some(stat)) = (index.entry(path), StatKey::of(listed)) else {
            continue;
        };
        let same = matches!(
            contents.get(path.as_str()),
            Some(CheckoutProjectionContent::File { file_id, byte_length, executable })
                if *file_id == old.file_id && *byte_length == old.length && *executable == old.executable
        );
        if same && stat == old.stat && old.verified_at < verified_at {
            let mut entry = old.clone();
            entry.verified_at = verified_at;
            refreshed.insert(path.clone(), entry);
            changed = true;
        }
    }
    // Binding also rebuilds the status view: without it, the next `status`
    // would read the refreshed files again.
    if !bound || changed {
        refreshed.bind(root, base);
        if let Some(step) = base_step {
            refreshed.set_base_step(step);
        }
        changed = true;
    }
    if changed && refreshed.save(store_root).is_err() {
        layrs_store_local::perf::count("status.index_refresh_unsaved", 1);
    }
}

/// Whether a folder comparison reads its base again after the scan.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Recheck {
    /// Required wherever an answer may lead to a write (`is_dirty`, diffs).
    Base,
    /// For `status`, on which nothing acts.
    No,
}
