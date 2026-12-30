//! Debug builds check every verdict of bounded admission against the complete
//! resolver, where history is small enough for it.
use super::*;

/// A batch the bounded resolver refuses to build, the complete resolver
/// refuses too.
pub(super) fn check_refusal(reader: &dyn ScmReader, batch: &WriteBatch, error: &StoreError) {
    let Ok(complete) = CompositeAdmissionResolver::build(reader, batch, false) else {
        return;
    };
    let expected = uncounted(|| complete.check_batch());
    assert!(
        expected.is_err() || matches!(error, StoreError::AdmissionBudgetExceeded { .. }),
        "bounded admission refused a batch the complete resolver accepts: {error:?}"
    );
}

pub(super) fn check_verdict(bounded: &CompositeAdmissionResolver<'_>, result: &Result<()>) {
    let complete = match CompositeAdmissionResolver::build(bounded.reader, bounded.batch, false) {
        // Independent: no process memo the bounded run filled.
        Ok(complete) => CompositeAdmissionResolver {
            chunk_source: bounded.chunk_source,
            memo_scope: None,
            ..complete
        },
        // History beyond the complete resolver's bounds, or durable history it
        // cannot load (damage bounded admission trusts by design): no verdict.
        Err(
            StoreError::AdmissionBudgetExceeded { .. }
            | StoreError::Corruption { .. }
            | StoreError::NotFound { .. },
        ) => return,
        Err(error) => {
            assert!(
                result.is_err(),
                "bounded admission accepts a batch the complete resolver refuses: {error:?}"
            );
            return;
        }
    };
    let expected = uncounted(|| complete.check_batch());
    // Its budgets on the history it walks give no verdict.
    if !matches!(expected, Err(StoreError::AdmissionBudgetExceeded { .. })) {
        assert_eq!(
            expected.is_ok(),
            result.is_ok(),
            "bounded admission disagrees with the complete resolver: bounded {result:?}, complete {expected:?}"
        );
    }
}

/// Runs `check` without counting its proofs, which tests count.
fn uncounted(check: impl FnOnce() -> Result<()>) -> Result<()> {
    #[cfg(any(test, feature = "test-support"))]
    let proofs = files::EXISTENCE_PROOFS.with(|count| count.get());
    let result = check();
    #[cfg(any(test, feature = "test-support"))]
    files::EXISTENCE_PROOFS.with(|count| count.set(proofs));
    result
}
