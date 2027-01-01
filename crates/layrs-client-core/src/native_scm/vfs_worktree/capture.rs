//! The capture of a VFS checkout: the provider lists the folder, the change
//! index vouches for what need not be read, and the journal brackets the
//! acceptance.
use super::super::vfs_capture::{assemble_snapshot, VfsCapturedSnapshot, VfsFileRecord};
use super::super::CaptureBase;
use super::*;
use layrs_vfs::{CaptureEvidence, CaptureFilter, ChangeSentinel, Checkpoint, ListedFile, Vouch};
use scm_v1::{
    change_index::{ChangeIndex, IndexEntry, StatKey},
    checkout::CheckoutProjectionEntry,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, MutexGuard},
};

/// Where the Worktree is: its active Operation and its accepted Step.
#[derive(Clone, PartialEq)]
struct Accepted {
    operation: OperationId,
    step: StepId,
}

/// While its sentinel stays quiet, no change was reported below the root
/// since before that capture listed it: the folder is still what it
/// captured, as git's fsmonitor reasons. Valid only while the Worktree's
/// Operation and accepted Step are still the ones it produced.
pub(super) struct QuietCapture {
    sentinel: ChangeSentinel,
    at: Accepted,
    counts: VfsCaptureCounts,
}

impl QuietCapture {
    /// What capturing the same folder again reports: the files it hashed are
    /// now proven, so reused.
    fn repeat(counts: VfsCaptureCounts) -> VfsCaptureCounts {
        VfsCaptureCounts {
            reused_files: counts.reused_files + counts.hashed_files,
            hashed_files: 0,
            hashed_bytes: 0,
            deleted_files: counts.deleted_files,
        }
    }
}

impl VfsWorktree {
    /// Requires the application to stop its writers until return. Effective
    /// file handles reject busy existing writers; namespace checks detect races.
    /// This does not promise an atomic transaction across unrelated applications.
    pub fn capture_quiesced(&mut self) -> Result<VfsCaptureReport> {
        self.capture_quiesced_with_faults(&NoVfsWorktreeFaults)
    }

    /// As `capture_quiesced`, reading every local byte: the full content
    /// verification required before deleting a Room (ADR 0025).
    pub fn capture_quiesced_verifying(&mut self) -> Result<VfsCaptureReport> {
        self.capture(&NoVfsWorktreeFaults, true)
    }

    pub fn capture_quiesced_with_faults(
        &mut self,
        faults: &dyn VfsWorktreeFaults,
    ) -> Result<VfsCaptureReport> {
        self.capture(faults, false)
    }

    /// `verify_all` ignores the change index: every local byte is read.
    fn capture(
        &mut self,
        faults: &dyn VfsWorktreeFaults,
        verify_all: bool,
    ) -> Result<VfsCaptureReport> {
        let _total = layrs_store_local::perf::span("vfs.capture");
        let at = self.start_capture(faults)?;
        // Armed first: before the previous sentinel is settled (so the two
        // leave no gap) and before the folder is listed. Without one (it
        // could not be armed), every capture lists.
        let mut sentinel = self.session.arm_change_sentinel().ok();
        if let Some(report) = self.repeat_quiet(&at, &mut sentinel, verify_all)? {
            return Ok(report);
        }
        let index = self.change_index()?;
        let verified_at = scm_v1::change_index::now();
        let filter = self.filter(&at.step)?;
        let kept_out = KeptOut::default();
        let mut scan = {
            let _span = layrs_store_local::perf::span("vfs.capture_checkpoint");
            let checkpoint = if verify_all {
                let filter = filter.map(|filter| kept_out.noting(filter));
                self.session.checkpoint_verifying(filter)
            } else {
                let trust = &mut |path: &RepoPath, listed: &ListedFile| vouch(&index, path, listed);
                self.session.checkpoint_trusting(trust, filter)
            };
            Scan {
                checkpoint: checkpoint
                    .map_err(|error| provider_stage("acquire capture checkpoint", error))?,
                sentinel,
                quiet: true,
            }
        };
        let entries = scan.entries();
        let captured = scan.assemble(&self.source, &entries)?;
        scan.revalidate("revalidate captured namespace")?;
        let next_index = {
            let _span = layrs_store_local::perf::span("vfs.capture.next_index");
            let next = next_change_index(&index, &scan.checkpoint, &captured, verified_at);
            (!next.same_entries(&index)).then_some(next)
        };
        for _ in 0..8 {
            let expected = self.locator.capture_base(&self.client, &at, faults)?;
            let prepare = layrs_store_local::perf::span("vfs.capture.prepare");
            let plan = match self.client.prepare_capture(
                &expected,
                captured.snapshot.clone(),
                MutationStamp::fresh()?,
            ) {
                Err(NativeClientError::StaleCapture) => continue,
                other => other?,
            };
            drop(prepare);
            let (accepted, changed) = match plan {
                // Nothing is committed for an unchanged capture: the listing
                // checked after assembly is enough (the change index it saves
                // is re-checked against fresh metadata at every use).
                CapturePlan::Unchanged { step_id } => {
                    let operation = at.operation.clone();
                    let step = step_id;
                    (Accepted { operation, step }, false)
                }
                CapturePlan::Change(change) => {
                    match scan.accept(&self.client, &mut self.journal, &change, faults)? {
                        Some(accepted) => (accepted, true),
                        None => continue,
                    }
                }
            };
            if next_index.is_some_and(|index| index.save(self.store_root()).is_err()) {
                layrs_store_local::perf::count("vfs.change_index_unsaved", 1);
            }
            let sentinel = scan.sentinel.take().filter(|_| scan.quiet);
            self.quiet = sentinel.map(|sentinel| QuietCapture {
                sentinel,
                at: accepted.clone(),
                counts: QuietCapture::repeat(captured.counts),
            });
            return Ok(VfsCaptureReport {
                step_id: accepted.step,
                active_operation_id: accepted.operation,
                changed,
                counts: captured.counts,
                ignored: verify_all.then(|| kept_out.lost(&entries)),
            });
        }
        Err(NativeClientError::StaleCapture)
    }

    /// Where the Worktree is, if it can be captured: an acceptance whose
    /// acknowledgment was cut short is settled first.
    fn start_capture(&mut self, faults: &dyn VfsWorktreeFaults) -> Result<Accepted> {
        let _span = layrs_store_local::perf::span("vfs.capture.journal_status");
        self.journal.resolve_capture(&JournalFaults(faults))?;
        self.journal.ensure_capture_capacity()?;
        let status = self.status()?;
        match status.capture_blocked_reason {
            Some(reason) => Err(reason.error()),
            None => Ok(Accepted {
                operation: status.active_operation_id,
                step: status.accepted_step_id,
            }),
        }
    }

    /// What the last capture found, again, if nothing changed since.
    fn repeat_quiet(
        &mut self,
        at: &Accepted,
        sentinel: &mut Option<ChangeSentinel>,
        verify_all: bool,
    ) -> Result<Option<VfsCaptureReport>> {
        let Some(previous) = self.quiet.take() else {
            return Ok(None);
        };
        let same = !verify_all && sentinel.is_some() && &previous.at == at;
        // Settled in every case (it ends there); quiet only counts when the
        // rest matches.
        if !previous.sentinel.settle() || !same {
            return Ok(None);
        }
        // The listing is skipped, never the provider checks.
        self.session
            .verify_root()
            .map_err(|error| provider_stage("verify quiet capture root", error))?;
        layrs_store_local::perf::count("vfs.capture_quiet", 1);
        let report = VfsCaptureReport {
            step_id: previous.at.step.clone(),
            active_operation_id: previous.at.operation.clone(),
            changed: false,
            counts: previous.counts,
            ignored: None,
        };
        self.quiet = sentinel.take().map(|sentinel| QuietCapture {
            sentinel,
            at: previous.at,
            counts: previous.counts,
        });
        Ok(Some(report))
    }

    /// ADR 0025: the change index lets the checkpoint admit, from the
    /// directory listing alone, each in-sync placeholder created for its
    /// path and each file whose proven content kept the same stat key.
    fn change_index(&self) -> Result<ChangeIndex> {
        if !ChangeIndex::is_enabled(self.store_root(), self.worktree_id()) {
            ChangeIndex::enable(self.store_root(), self.worktree_id(), self.checkout_root())?;
        }
        let mut index = ChangeIndex::load(self.store_root(), self.worktree_id())
            .ok_or(NativeClientError::Missing("change index"))?;
        index.restore_margin(self.checkout_root());
        Ok(index)
    }

    fn filter(&self, accepted: &StepId) -> Result<Option<CaptureFilter>> {
        let _span = layrs_store_local::perf::span("vfs.capture.filter");
        capture_filter(self.checkout_root(), self.source.as_ref(), &mut || {
            let store = self.client.open_store()?;
            let reader = NativeScmReader::new(&store)?;
            super::super::projection::read_admitted_step_projection(
                &reader,
                self.locator.creation.worktree.space_id(),
                accepted,
                Some(store.layout().root()),
            )
        })
    }
}

impl VfsWorktreeLocator {
    /// The base of a capture of the Worktree, if it is still `at` that place.
    fn capture_base(
        &self,
        client: &NativeClient,
        at: &Accepted,
        faults: &dyn VfsWorktreeFaults,
    ) -> Result<CaptureBase> {
        let _span = layrs_store_local::perf::span("vfs.capture.base");
        let store = client.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let (current, _, state) = self.current(&reader)?;
        if current.active_operation_id() != &at.operation || state.base_step_id() != Some(&at.step)
        {
            return Err(NativeClientError::StaleCapture);
        }
        drop(reader);
        drop(store);
        faults.before_capture_base()?;
        let expected = client.capture_base(self.worktree_id())?;
        // Refreshing global heads/generation is allowed only while the
        // Worktree still has the exact Operation observed before scanning.
        // The earlier independent read cannot establish this CAS binding.
        if expected.operation_id() != &at.operation {
            return Err(NativeClientError::StaleCapture);
        }
        Ok(expected)
    }
}

type Evidence = (RepoPath, CaptureEvidence);

/// The folder as a capture read it, and what watches it since.
struct Scan<'s> {
    checkpoint: Checkpoint<'s>,
    /// Armed before the checkpoint listed the folder.
    sentinel: Option<ChangeSentinel>,
    /// Whether no revalidation had to list the folder again. After any reported
    /// change the last sentinel no longer stands for this capture: the next
    /// capture lists (as when the first sentinel saw the change).
    quiet: bool,
}

impl Scan<'_> {
    fn entries(&self) -> Vec<Evidence> {
        self.checkpoint
            .entries()
            .iter()
            .map(|entry| (entry.path.clone(), entry.evidence.clone()))
            .collect()
    }

    fn assemble(
        &mut self,
        source: &Arc<VerifiedVfsSnapshot>,
        entries: &[Evidence],
    ) -> Result<VfsCapturedSnapshot> {
        let _span = layrs_store_local::perf::span("vfs.capture.assemble");
        assemble_snapshot(
            source,
            entries.iter().map(|(path, evidence)| (path, evidence)),
            &mut |path, output| {
                self.checkpoint
                    .with_reader(path, |reader| {
                        io::copy(reader, output)?;
                        Ok(())
                    })
                    .map_err(|error| provider_stage("read capture checkpoint file", error))
            },
        )
    }

    /// Skips the folder listing while the sentinel armed before the last one
    /// saw nothing (it is chained, never left with a gap).
    fn revalidate(&mut self, stage: &'static str) -> Result<()> {
        let _span = layrs_store_local::perf::span("vfs.capture.revalidate");
        let quiet = self
            .checkpoint
            .revalidate_namespace_watched(&mut self.sentinel)
            .map_err(|error| provider_stage(stage, error))?;
        if quiet {
            layrs_store_local::perf::count("vfs.capture.revalidate_quiet", 1);
        }
        self.quiet &= quiet;
        Ok(())
    }

    /// Accepts `change` while the folder is still the one read. `None` when
    /// another writer moved the references first.
    fn accept(
        &mut self,
        client: &NativeClient,
        journal: &mut VfsRecovery,
        change: &PreparedMutation,
        faults: &dyn VfsWorktreeFaults,
    ) -> Result<Option<Accepted>> {
        let journal_faults = JournalFaults(faults);
        self.revalidate("revalidate prepared capture")?;
        let intent = journal.prepare_capture(change.batch(), change.step_id(), &journal_faults)?;
        self.revalidate("revalidate before acceptance")?;
        let accepted = client.accept(change);
        if accepted.is_ok() {
            faults.after_capture_accept()?;
        }
        if journal.resolve_capture(&journal_faults)? == Some(true) {
            self.revalidate("revalidate acknowledged capture")?;
            return Ok(Some(Accepted {
                operation: intent.operation_id,
                step: intent.step_id,
            }));
        }
        match accepted {
            Err(NativeClientError::Store(StoreError::CasMismatch { .. })) => Ok(None),
            Err(error) => Err(error),
            Ok(_) => Err(NativeClientError::InvalidState(
                "capture acceptance has no durable receipt",
            )),
        }
    }
}

/// What the filter keeps out of a verifying capture, noted as the checkpoint
/// meets it (its own metadata-only walk, the attached control entry excepted):
/// deleting the folder would lose it.
#[derive(Clone, Default)]
pub(super) struct KeptOut(Arc<Mutex<BTreeSet<String>>>);

impl KeptOut {
    pub(super) fn paths(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn noting(&self, filter: CaptureFilter) -> CaptureFilter {
        let kept_out = self.clone();
        Arc::new(move |path: &str, directory: bool| {
            let skipped = filter(path, directory);
            if skipped {
                kept_out.paths().insert(path.to_owned());
            }
            skipped
        })
    }

    /// The first ones a deletion would lose: enough to refuse it, in a reply
    /// of bounded size. What the filter named but the checkpoint walked anyway
    /// (tracked content) is captured, hence not lost. Deletion evidence is not
    /// content: a tracked file replaced by an ignored folder stays listed.
    pub(super) fn lost(&self, entries: &[Evidence]) -> Vec<String> {
        const REPORTED: usize = 6;
        let captured: BTreeSet<&str> = entries
            .iter()
            .filter(|(_, evidence)| !matches!(evidence, CaptureEvidence::Deleted { .. }))
            .map(|(path, _)| path.as_str())
            .collect();
        let is_captured = |ignored: &str| {
            let inside = format!("{ignored}/");
            let first_inside = captured.range(inside.as_str()..).next();
            captured.contains(ignored) || first_inside.is_some_and(|path| path.starts_with(&inside))
        };
        let paths = self.paths();
        let lost = paths.iter().filter(|ignored| !is_captured(ignored));
        lost.take(REPORTED).cloned().collect()
    }
}

/// What `index` proves of a listed file, unread.
pub(super) fn vouch(index: &ChangeIndex, path: &RepoPath, listed: &ListedFile) -> Option<Vouch> {
    let entry = index.entry(path.as_str())?;
    match (entry.native, listed.placeholder) {
        (Some(native), Some(placeholder)) => {
            (placeholder.in_sync && native == listed.native_index && entry.length == listed.size)
                .then_some(Vouch::Base)
        }
        (Some(_), None) => None,
        (None, _) => {
            let stat = StatKey::from_listing(
                listed.size,
                listed.last_write,
                listed.creation,
                listed.attributes,
            )?;
            index
                .trusted(path.as_str(), &stat)
                .map(|entry| Vouch::Content(entry.file_id.clone()))
        }
    }
}

/// The root `.layrsignore` rules, as an ordinary capture applies them: an
/// ignored path is neither read nor captured unless it is already tracked
/// (in the provider catalog, checked by the provider, or in the accepted
/// Step, read by `accepted` only when there are rules). Never the change
/// index: an unsynced cache, it can miss a path an interrupted capture had
/// accepted. `None` without rules.
fn capture_filter(
    root: &Path,
    source: &VerifiedVfsSnapshot,
    accepted: &mut dyn FnMut() -> Result<Vec<CheckoutProjectionEntry>>,
) -> Result<Option<CaptureFilter>> {
    const ERROR_CLOUD_FILE_ACCESS_DENIED: i32 = 395;
    let bytes = match std::fs::read(root.join(".layrsignore")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        // The provider cannot hydrate its own placeholder: one not yet
        // hydrated was never written, so it holds its verified base bytes.
        Err(error) if error.raw_os_error() == Some(ERROR_CLOUD_FILE_ACCESS_DENIED) => {
            let path = RepoPath::parse(".layrsignore")?;
            let entry = source
                .catalog()
                .entry(&path)
                .ok_or(NativeClientError::Missing("base .layrsignore"))?;
            if entry.size > 64 * 1024 {
                return Err(NativeClientError::InvalidState(
                    ".layrsignore exceeds 64 KiB",
                ));
            }
            let mut bytes = vec![0; entry.size as usize];
            source
                .read_exact_at(&entry.file_id, 0, &mut bytes, &Cancellation::default())
                .map_err(|error| provider_stage("read base .layrsignore", error))?;
            bytes
        }
        Err(error) => return Err(error.into()),
    };
    ignore_filter(&bytes, accepted)
}

/// The rules of a `.layrsignore` that holds `bytes`, beside the tracked paths of
/// `accepted`. `None` without rules.
pub(super) fn ignore_filter(
    bytes: &[u8],
    accepted: &mut dyn FnMut() -> Result<Vec<CheckoutProjectionEntry>>,
) -> Result<Option<CaptureFilter>> {
    let rules = scm_v1::checkout_ignore::IgnoreRules::parse_bytes(bytes)?;
    if rules.is_empty() {
        return Ok(None);
    }
    let captured: BTreeSet<String> = accepted()?.into_iter().map(|entry| entry.path).collect();
    Ok(Some(Arc::new(move |path: &str, directory: bool| {
        if !rules.ignores(path, directory) || (directory && rules.has_exceptions) {
            return false;
        }
        if directory {
            let prefix = format!("{path}/");
            !captured
                .range(prefix.clone()..)
                .next()
                .is_some_and(|tracked| tracked.starts_with(&prefix))
        } else {
            !captured.contains(path)
        }
    })))
}

/// The change index proven by one accepted capture (ADR 0025): placeholders
/// admitted as their base keep their native number, vouched files keep their
/// entry, hashed files get a fresh entry from the listing observed before
/// they were read, and everything else is forgotten.
fn next_change_index(
    index: &ChangeIndex,
    checkpoint: &layrs_vfs::Checkpoint<'_>,
    captured: &VfsCapturedSnapshot,
    verified_at: i64,
) -> ChangeIndex {
    let hashed: BTreeMap<&RepoPath, &VfsFileRecord> = captured
        .files
        .iter()
        .filter(|file| !file.immutable_source)
        .map(|file| (&file.path, file))
        .collect();
    let mut next = index.clone();
    next.clear();
    for inspection in checkpoint.entries() {
        let path = &inspection.path;
        let Some(listed) = checkpoint.listed(path) else {
            continue;
        };
        let Some(stat) = StatKey::from_listing(
            listed.size,
            listed.last_write,
            listed.creation,
            listed.attributes,
        ) else {
            continue;
        };
        let entry = match &inspection.evidence {
            CaptureEvidence::Immutable { file_id, size, .. } => IndexEntry {
                file_id: file_id.clone(),
                length: *size,
                executable: false,
                stat,
                verified_at: index
                    .entry(path.as_str())
                    .filter(|old| old.native == Some(listed.native_index))
                    .map_or(verified_at, |old| old.verified_at),
                native: Some(listed.native_index),
            },
            CaptureEvidence::Vouched { .. } => match index.entry(path.as_str()) {
                Some(old) => old.clone(),
                None => continue,
            },
            CaptureEvidence::NeedsHash { .. } => match hashed.get(path) {
                Some(file) => IndexEntry {
                    file_id: file.file_id.clone(),
                    length: file.byte_length,
                    executable: false,
                    stat,
                    verified_at,
                    native: None,
                },
                None => continue,
            },
            CaptureEvidence::Deleted { .. } => continue,
        };
        next.insert(path.as_str().to_owned(), entry);
    }
    next
}
