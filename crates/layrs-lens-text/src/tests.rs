use super::*;
use layrs_lens_sdk::{
    LENS_CONTRACT_VERSION, LensReconcileInput, LensReconcileResultStatus, LensReconcileSide,
};

#[test]
fn manifest_matches_text_golden_contract() {
    let manifest = manifest();
    let pin = manifest.pin().expect("built-in Lens pin");

    assert_eq!(manifest.contract_version, LENS_CONTRACT_VERSION);
    assert_eq!(manifest.id, TEXT_LENS_ID);
    assert_eq!(manifest.name, "Text");
    assert_eq!(manifest.version, TEXT_LENS_VERSION);
    assert_eq!(manifest.digest.as_deref(), Some(TEXT_LENS_DIGEST));
    assert_eq!(pin.lens_id, TEXT_LENS_ID);
    assert_eq!(pin.version, TEXT_LENS_VERSION);
    assert_eq!(pin.digest, TEXT_LENS_DIGEST);
    assert_eq!(
        manifest.analyzer.supported_media_types,
        vec!["text/plain", "text/markdown"]
    );
    assert_eq!(
        manifest.analyzer.file_extensions,
        vec!["txt", "md", "markdown", "rst", "log"]
    );
    assert_eq!(
        manifest.analyzer.capabilities,
        vec![
            LensCapability::View,
            LensCapability::Diff,
            LensCapability::Reconcile,
            LensCapability::Metadata,
            LensCapability::Preview,
            LensCapability::References,
        ]
    );
    assert_eq!(manifest.viewer.preview_kinds, vec![PreviewKind::Text]);
    assert_eq!(manifest.viewer.diff_kinds, vec![DiffKind::TextLines]);
    assert!(manifest.viewer.reconcile_statuses.is_empty());
    assert!(manifest.resolution_methods.file.is_empty());
    assert_eq!(
        manifest.resolution_methods.block,
        vec![
            ResolutionMethod::Existing,
            ResolutionMethod::Incoming,
            ResolutionMethod::Both,
            ResolutionMethod::Manual,
        ]
    );
}

#[test]
fn reconcile_auto_merges_non_overlapping_edits() {
    let result = reconcile_case(
        b"a\nb\nc\nd\n",
        b"a\nours-b\nc\nd\n",
        b"a\nb\ntheirs-c\nd\n",
    );

    assert_eq!(result.status, LensReconcileResultStatus::AutoResolved);
    assert_eq!(
        String::from_utf8(result.resolved.expect("resolved").bytes).expect("utf8"),
        "a\nours-b\ntheirs-c\nd\n"
    );
}

#[test]
fn reconcile_auto_merges_same_edit_on_both_sides() {
    let result = reconcile_case(b"a\nb\n", b"a\nshared\n", b"a\nshared\n");

    assert_eq!(result.status, LensReconcileResultStatus::AutoResolved);
    assert_eq!(
        String::from_utf8(result.resolved.expect("resolved").bytes).expect("utf8"),
        "a\nshared\n"
    );
}

#[test]
fn reconcile_reports_canonical_text_conflict_blocks() {
    let result = reconcile_case(
        b"a\nx\nb\ny\nc\n",
        b"a\nours-x\nb\nours-y\nc\n",
        b"a\ntheirs-x\nb\ntheirs-y\nc\n",
    );

    assert_eq!(result.status, LensReconcileResultStatus::Conflicted);
    assert_eq!(result.blocks.len(), 2);
    assert_eq!(result.blocks[0].block_id, "block-1");
    assert_eq!(result.blocks[1].block_id, "block-2");
    assert_eq!(
        result.blocks[0].methods,
        vec![
            ResolutionMethod::Existing,
            ResolutionMethod::Incoming,
            ResolutionMethod::Both,
            ResolutionMethod::Manual,
        ]
    );
    assert!(result.file_methods.is_empty());
    let marked = String::from_utf8(result.conflict.expect("conflict").bytes).expect("utf8");
    assert_eq!(marked.matches("<<<<<<< target:target").count(), 2);
    assert!(marked.contains("ours-x"));
    assert!(marked.contains("theirs-y"));
}

#[test]
fn reconcile_rejects_non_utf8_text() {
    let result = reconcile_case(b"base\n", b"existing\n", b"\xffincoming\n");

    assert_eq!(result.status, LensReconcileResultStatus::Unsupported);
    assert!(result.summary.contains("not valid UTF-8"));
}

#[test]
fn reconcile_preserves_crlf_and_trailing_newline() {
    let result = reconcile_case(b"a\r\nb\r\n", b"a\r\nours\r\n", b"a\r\nours\r\n");

    assert_eq!(result.status, LensReconcileResultStatus::AutoResolved);
    assert_eq!(result.resolved.expect("resolved").bytes, b"a\r\nours\r\n");
}

#[test]
fn reconcile_preserves_matching_deletion_as_absent() {
    let result = reconcile_text(LensReconcileInput {
        path: None,
        media_type: Some("text/plain"),
        base: side(Some(b"base\n")),
        ours: side(None),
        theirs: side(None),
        ours_label: "target",
        theirs_label: "source",
    });

    let resolved = result.resolved.expect("resolved tombstone");
    assert_eq!(result.status, LensReconcileResultStatus::AutoResolved);
    assert!(!resolved.exists);
    assert!(resolved.bytes.is_empty());
}

#[test]
fn reconcile_distinguishes_empty_present_from_deletion() {
    let result = reconcile_text(LensReconcileInput {
        path: None,
        media_type: Some("text/plain"),
        base: side(None),
        ours: side(Some(b"")),
        theirs: side(Some(b"")),
        ours_label: "target",
        theirs_label: "source",
    });

    let resolved = result.resolved.expect("resolved empty file");
    assert_eq!(result.status, LensReconcileResultStatus::AutoResolved);
    assert!(resolved.exists);
    assert!(resolved.bytes.is_empty());
}

#[test]
fn reconcile_propagates_one_sided_deletion_when_other_side_is_unchanged() {
    let result = reconcile_text(LensReconcileInput {
        path: None,
        media_type: Some("text/plain"),
        base: side(Some(b"base\n")),
        ours: side(Some(b"base\n")),
        theirs: side(None),
        ours_label: "target",
        theirs_label: "source",
    });

    assert!(!result.resolved.expect("resolved tombstone").exists);
}

fn reconcile_case(base: &[u8], existing: &[u8], incoming: &[u8]) -> LensReconcileResult {
    reconcile_text(LensReconcileInput {
        path: None,
        media_type: Some("text/plain"),
        base: side(Some(base)),
        ours: side(Some(existing)),
        theirs: side(Some(incoming)),
        ours_label: "target",
        theirs_label: "source",
    })
}

fn side(content: Option<&[u8]>) -> LensReconcileSide<'_> {
    let bytes = content.unwrap_or_default();
    LensReconcileSide {
        exists: content.is_some(),
        bytes,
        content_hash: None,
        size: bytes.len() as u64,
    }
}
