//! Pure, bounded reconciliation of a single regular file. This is a building
//! block, not an accepted Weave: it creates no Step, receipt, CAS or references.
//! The request retains exact values, including Absent. Tree modes, DAG bases,
//! canonical ConflictObject term IDs and receipt profiles belong to the next
//! integration layer and must not be inferred from these execution-local roles.

use layrs_lens_sdk::{
    LensManifest, LensReconcileContent, LensReconcileRequest, LensReconcileResult,
    LensReconcileResultStatus, LensReconcileSideContract, sha256_digest,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum NativeLens {
    Text,
    Code,
}

/// Deterministic work limits, not a wall-clock timeout or sandbox memory quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileMergeLimits {
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
    pub max_diff_cells: usize,
    pub max_blocks: usize,
    pub max_segments: usize,
}

impl Default for FileMergeLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: 1024 * 1024,
            max_output_bytes: 4 * 1024 * 1024,
            max_diff_cells: 1_000_000,
            max_blocks: 4096,
            max_segments: 16384,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FailureAction {
    Reject,
    StructuralFallback,
}

/// An explicit local execution policy. This is not the complete, hashed
/// DeterminismProfile from ADR 0010; admission must record that profile later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileMergePolicy {
    pub unsupported: FailureAction,
    pub quota: FailureAction,
    pub limits: FileMergeLimits,
}

impl Default for FileMergePolicy {
    /// A file that its Lens cannot merge becomes a conflict of its own.
    fn default() -> Self {
        Self {
            unsupported: FailureAction::StructuralFallback,
            quota: FailureAction::StructuralFallback,
            limits: FileMergeLimits::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FallbackReason {
    UnsupportedLens,
    UnsupportedContent,
    OrderDependentOutput,
    InputLimit,
    DiffWorkLimit,
    OutputLimit,
    /// The Lens used up its fuel or its linear memory.
    ExecutionLimit,
    /// The Lens trapped, refused its input or gave an invalid output.
    LensFailure,
}

impl FileMergePolicy {
    /// What to do with a file that `reason` keeps from being merged.
    pub(crate) fn action(&self, reason: FallbackReason) -> FailureAction {
        match reason {
            FallbackReason::InputLimit
            | FallbackReason::DiffWorkLimit
            | FallbackReason::OutputLimit
            | FallbackReason::ExecutionLimit => self.quota,
            FallbackReason::UnsupportedLens
            | FallbackReason::UnsupportedContent
            | FallbackReason::OrderDependentOutput
            | FallbackReason::LensFailure => self.unsupported,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FileMergeError {
    InvalidInput(String),
    PinMismatch,
    ContentDigestMismatch,
    InvalidOutput(String),
    Rejected(FallbackReason),
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum FileMergeOutcome {
    /// Includes clean values or structured semantic blocks. Conflict marker
    /// bytes are preview data; callers must persist variants, not those markers.
    Semantic(LensReconcileResult),
    /// No side was selected and no bytes were decoded or rewritten.
    Structural(FallbackReason),
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FileMergePlan {
    pub request: LensReconcileRequest,
    pub policy: FileMergePolicy,
    pub outcome: FileMergeOutcome,
}

/// Pins the opt-in native implementation, including the wrapper and SDK sources.
/// Source line endings are normalized so Windows and Unix checkouts agree.
/// This pin is deliberately distinct from legacy registry pins.
pub fn native_manifest(lens: NativeLens) -> LensManifest {
    let mut manifest = match lens {
        NativeLens::Code => layrs_lens_code::reconciliation_manifest(),
        NativeLens::Text => layrs_lens_text::manifest(),
    };
    // v1 is an immutable historical contract. The original source fingerprint
    // is frozen so additive SDK metadata cannot silently invalidate the shipped
    // guest's exact pin or already admitted receipts. Algorithm changes need v2.
    manifest.digest =
        Some("sha256:ed9ac77e4fb97df1bc5ce451d0cd355a4a72f945cff45fecbd21e794e93489b7".into());
    manifest
}

/// What a request counts for `max_input_bytes`: labels and path included, so
/// that markers cannot amplify unbounded caller-controlled labels.
pub(crate) fn input_bytes(request: &LensReconcileRequest) -> Option<usize> {
    [
        request.base.bytes.len(),
        request.existing.bytes.len(),
        request.incoming.bytes.len(),
        request.path.len(),
        request.labels.existing.len(),
        request.labels.incoming.len(),
        request.media_type.as_ref().map_or(0, String::len),
        request.lens.lens_id.len(),
        request.lens.version.len(),
        request.lens.digest.len(),
    ]
    .into_iter()
    .try_fold(0usize, usize::checked_add)
}

/// Reuses canonical Lens request/result validation. Malformed values, wrong
/// content digests and mismatching known pins always reject, even when fallback
/// is enabled. Unknown Lenses may only produce structural output.
pub fn reconcile_file(
    request: &LensReconcileRequest,
    policy: FileMergePolicy,
) -> Result<FileMergePlan, FileMergeError> {
    let lens = admit(request, policy.limits)?;
    let result = match lens {
        Some(lens) => resolve(request, lens, policy.limits),
        None => Err(Stop::Keep(FallbackReason::UnsupportedLens)),
    };
    let outcome = match result {
        Ok(result) => FileMergeOutcome::Semantic(result),
        Err(Stop::Keep(reason)) => match policy.action(reason) {
            FailureAction::Reject => return Err(FileMergeError::Rejected(reason)),
            FailureAction::StructuralFallback => FileMergeOutcome::Structural(reason),
        },
        Err(Stop::Invalid(error)) => return Err(error),
    };
    Ok(FileMergePlan {
        request: request.clone(),
        policy,
        outcome,
    })
}

/// Why no semantic result is made.
enum Stop {
    /// The file stays whole, if the policy lets it.
    Keep(FallbackReason),
    Invalid(FileMergeError),
}

/// Checks `request` before any payload is copied, and finds its Lens.
fn admit(
    request: &LensReconcileRequest,
    limits: FileMergeLimits,
) -> Result<Option<NativeLens>, FileMergeError> {
    request
        .validate()
        .map_err(|e| FileMergeError::InvalidInput(e.to_string()))?;
    layrs_core::scm::RepoPath::parse(request.path.as_str())
        .map_err(|e| FileMergeError::InvalidInput(e.to_string()))?;
    let lens = match request.lens.lens_id.as_str() {
        layrs_lens_text::TEXT_LENS_ID => Some(NativeLens::Text),
        layrs_lens_code::CODE_LENS_ID => Some(NativeLens::Code),
        _ => None,
    };
    if lens.is_some_and(|lens| native_manifest(lens).pin().as_ref() != Some(&request.lens)) {
        return Err(FileMergeError::PinMismatch);
    }
    if input_bytes(request).is_none_or(|size| size > limits.max_input_bytes) {
        // A fallback would still clone an unbounded request. Admission must
        // reject this input rather than pretending a fallback meets its quota.
        return Err(FileMergeError::Rejected(FallbackReason::InputLimit));
    }
    for side in [&request.base, &request.existing, &request.incoming] {
        let digest = side.content_hash.as_ref();
        if digest.is_some_and(|digest| *digest != sha256_digest(&side.bytes)) {
            return Err(FileMergeError::ContentDigestMismatch);
        }
    }
    Ok(lens)
}

fn resolve(
    request: &LensReconcileRequest,
    lens: NativeLens,
    limits: FileMergeLimits,
) -> Result<LensReconcileResult, Stop> {
    // Trivial byte-wise rules also handle binary data and Absent faithfully.
    if let Some(side) = unopposed(request) {
        if side.bytes.len() > limits.max_output_bytes {
            return Err(Stop::Keep(FallbackReason::OutputLimit));
        }
        return Ok(LensReconcileResult::auto_resolved(
            "Identical or unchanged whole value",
            LensReconcileContent {
                exists: side.exists,
                bytes: side.bytes.clone(),
            },
        ));
    }
    if [&request.base, &request.existing, &request.incoming]
        .iter()
        .any(|side| !side.exists || std::str::from_utf8(&side.bytes).is_err())
    {
        return Err(Stop::Keep(FallbackReason::UnsupportedContent));
    }
    check_work(request, limits)?;
    let result = run_both_ways(request, lens)?;
    if result.blocks.len() > limits.max_blocks
        || result.segments.len() > limits.max_segments
        || output_bytes(&result).is_none_or(|size| size > limits.max_output_bytes)
    {
        return Err(Stop::Keep(FallbackReason::OutputLimit));
    }
    Ok(result)
}

/// The side to take when at most one of them changed the file, or both alike.
fn unopposed(request: &LensReconcileRequest) -> Option<&LensReconcileSideContract> {
    let (base, existing, incoming) = (&request.base, &request.existing, &request.incoming);
    if same_value(existing, incoming) || same_value(base, incoming) {
        Some(existing)
    } else if same_value(base, existing) {
        Some(incoming)
    } else {
        None
    }
}

/// Bounds the comparisons and the output of the Lens before it allocates them.
fn check_work(request: &LensReconcileRequest, limits: FileMergeLimits) -> Result<(), Stop> {
    // One more than its lines: a row or a column of the comparison.
    let lines = |side: &LensReconcileSideContract| {
        let ends = side.bytes.iter().filter(|b| **b == b'\n').count();
        ends + usize::from(side.bytes.last().is_some_and(|b| *b != b'\n')) + 1
    };
    let [base, existing, incoming] =
        [&request.base, &request.existing, &request.incoming].map(lines);
    // Both orders run, so account for both passes.
    let cells = existing
        .checked_add(incoming)
        .and_then(|n| n.checked_mul(base))
        .and_then(|n| n.checked_mul(2));
    if cells.is_none_or(|n| n > limits.max_diff_cells) {
        return Err(Stop::Keep(FallbackReason::DiffWorkLimit));
    }
    // Conservatively budget repeated marker labels and retained block/segment
    // text; the actual output is checked too.
    let labels = [&request.labels.existing, &request.labels.incoming];
    let marker = labels
        .iter()
        .try_fold(128usize, |sum, label| sum.checked_add(label.len()));
    let markers = [base, existing, incoming]
        .into_iter()
        .try_fold(0usize, usize::checked_add)
        .zip(marker)
        .and_then(|(lines, width)| lines.checked_mul(width));
    let output = input_bytes(request)
        .and_then(|bytes| bytes.checked_mul(8))
        .zip(markers)
        .and_then(|(bytes, markers)| bytes.checked_add(markers));
    if output.is_none_or(|n| n > limits.max_output_bytes) {
        return Err(Stop::Keep(FallbackReason::OutputLimit));
    }
    Ok(())
}

/// Line merging can concatenate competing insertions at the same boundary in
/// side order. Such ordering must never select accepted bytes: a clean result
/// must come out of both orders.
fn run_both_ways(
    request: &LensReconcileRequest,
    lens: NativeLens,
) -> Result<LensReconcileResult, Stop> {
    let input = request
        .try_as_execution_input()
        .map_err(|e| Stop::Invalid(FileMergeError::InvalidInput(e.to_string())))?;
    let execute = |input| {
        let result = match lens {
            NativeLens::Text => layrs_lens_text::reconcile_text(input),
            NativeLens::Code => layrs_lens_code::reconcile_code(input),
        };
        match result.validate() {
            Ok(()) => Ok(result),
            Err(e) => Err(Stop::Invalid(FileMergeError::InvalidOutput(e.to_string()))),
        }
    };
    let result = execute(input)?;
    if result.status == LensReconcileResultStatus::Unsupported {
        return Err(Stop::Keep(FallbackReason::UnsupportedContent));
    }
    if result.status == LensReconcileResultStatus::AutoResolved {
        let reverse = execute(layrs_lens_sdk::LensReconcileInput {
            ours: input.theirs,
            theirs: input.ours,
            ours_label: input.theirs_label,
            theirs_label: input.ours_label,
            ..input
        })?;
        if reverse.status != result.status || reverse.resolved != result.resolved {
            return Err(Stop::Keep(FallbackReason::OrderDependentOutput));
        }
    }
    Ok(result)
}

fn output_bytes(result: &LensReconcileResult) -> Option<usize> {
    let contents = result.resolved.iter().chain(&result.conflict);
    let blocks = result.blocks.iter();
    let segments = result.segments.iter();
    contents
        .map(|content| content.bytes.len())
        .chain(blocks.flat_map(|b| [b.base.len(), b.ours.len(), b.theirs.len()]))
        .chain(segments.map(|s| s.text.as_ref().map_or(0, String::len)))
        .try_fold(0usize, usize::checked_add)
}

fn same_value(a: &LensReconcileSideContract, b: &LensReconcileSideContract) -> bool {
    a.exists == b.exists && a.bytes == b.bytes
}

#[cfg(test)]
mod tests;
