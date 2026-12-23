use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::*;

#[test]
fn viewer_contract_does_not_invent_reconcile_support() {
    let viewer = ViewerContract::new(
        "viewer",
        "Component",
        vec![PreviewKind::Text],
        vec![DiffKind::TextLines],
    );

    assert!(viewer.reconcile_statuses.is_empty());
}

#[test]
fn manifest_defaults_to_versioned_unpinned_contract() {
    let manifest = LensManifest::new(
        "lens",
        "Lens",
        "0.0.0",
        AnalyzerContract {
            supported_media_types: Vec::new(),
            file_extensions: Vec::new(),
            capabilities: Vec::new(),
        },
        ViewerContract::new("viewer", "Viewer", Vec::new(), Vec::new()),
    );

    assert_eq!(manifest.contract_version, LENS_CONTRACT_VERSION);
    assert_eq!(manifest.resolution_methods, ResolutionMethods::default());
    assert!(manifest.pin().is_none());
}

#[test]
fn reconcile_statuses_have_stable_wire_labels() {
    assert_eq!(ReconcileStatus::Unsupported.as_str(), "unsupported");
    assert_eq!(
        ReconcileStatus::NeedsManualResolution.as_str(),
        "needs_manual_resolution"
    );
    assert_eq!(ReconcileStatus::AutoResolvable.as_str(), "auto_resolvable");
}

#[test]
fn scoped_methods_reject_the_wrong_scope() {
    let value = serde_json::json!([{"method": "existing", "scope": "block"}]);
    let error = serde_json::from_value::<ResolutionMethods>(value)
        .expect("mixed manifest scopes remain valid")
        .file;
    assert!(error.is_empty());

    let result = serde_json::json!({
        "status": "conflicted",
        "summary": "conflict",
        "resolutionMethods": [{"method": "existing", "scope": "block"}],
        "blocks": [],
        "segments": [],
        "fields": {}
    });
    assert!(serde_json::from_value::<LensReconcileResult>(result).is_err());
}

#[test]
fn canonical_reconcile_deserialization_rejects_contradictory_states() {
    let both_payloads = serde_json::json!({
        "status": "auto_resolved",
        "summary": "contradictory",
        "resolved": {"exists": true, "bytes": [1]},
        "conflict": {"exists": true, "bytes": [2]},
        "resolutionMethods": [],
        "blocks": [],
        "segments": [],
        "fields": {}
    });
    let error = serde_json::from_value::<LensReconcileResult>(both_payloads)
        .expect_err("resolved plus conflict must be rejected");
    assert!(error.to_string().contains("forbids conflict content"));

    let unsupported_methods = serde_json::json!({
        "status": "unsupported",
        "summary": "contradictory",
        "resolutionMethods": [{"method": "manual", "scope": "file"}],
        "blocks": [],
        "segments": [],
        "fields": {}
    });
    let error = serde_json::from_value::<LensReconcileResult>(unsupported_methods)
        .expect_err("unsupported methods must be rejected");
    assert!(error.to_string().contains("forbids resolution methods"));

    let missing_conflict = serde_json::json!({
        "status": "conflicted",
        "summary": "missing conflict",
        "resolutionMethods": [],
        "blocks": [],
        "segments": [],
        "fields": {}
    });
    let error = serde_json::from_value::<LensReconcileResult>(missing_conflict)
        .expect_err("conflicted without conflict must be rejected");
    assert!(error.to_string().contains("requires conflict content"));
}

#[test]
fn reconcile_tombstones_require_coherent_bytes_size_hash_and_existence() {
    let present_empty = serde_json::json!({"exists": true, "bytes": [], "size": 0});
    serde_json::from_value::<LensReconcileSideContract>(present_empty)
        .expect("an empty present file is valid");

    let vectors = contract_negative_vectors();
    for vector in vectors.reconcile_sides {
        assert!(
            serde_json::from_value::<LensReconcileSideContract>(vector.value).is_err(),
            "{}",
            vector.name
        );
    }

    serde_json::from_value::<LensReconcileContent>(
        serde_json::json!({"exists": true, "bytes": []}),
    )
    .expect("an empty present result is valid");
    serde_json::from_value::<LensReconcileContent>(
        serde_json::json!({"exists": false, "bytes": []}),
    )
    .expect("a canonical tombstone is valid");
    for vector in vectors.reconcile_contents {
        assert!(
            serde_json::from_value::<LensReconcileContent>(vector.value).is_err(),
            "{}",
            vector.name
        );
    }

    let mut invalid_tombstone = LensReconcileSideContract::absent();
    invalid_tombstone.bytes.push(1);
    assert!(serde_json::to_value(invalid_tombstone).is_err());
}

#[test]
fn canonical_reconcile_rejects_unknown_methods_and_legacy_alias_fields() {
    let banana = serde_json::json!({
        "status": "conflicted",
        "summary": "unknown method",
        "conflict": {"exists": true, "bytes": []},
        "resolutionMethods": [{"method": "banana", "scope": "file"}],
        "blocks": [],
        "segments": [],
        "fields": {}
    });
    assert!(serde_json::from_value::<LensReconcileResult>(banana).is_err());

    let contradictory_alias = serde_json::json!({
        "status": "conflicted",
        "summary": "legacy alias",
        "conflict": {"exists": true, "bytes": []},
        "resolutionMethods": [],
        "blocks": [{
            "blockId": "block-1",
            "base": "base",
            "existing": "canonical",
            "ours": "legacy",
            "incoming": "incoming",
            "resolutionMethods": []
        }],
        "segments": [{"kind": "block", "blockId": "block-1"}],
        "fields": {}
    });
    let error = serde_json::from_value::<LensReconcileResult>(contradictory_alias)
        .expect_err("canonical Rust input must reject legacy alias fields");
    assert!(error.to_string().contains("unknown field `ours`"));
}

#[test]
fn reconcile_constructors_and_serialization_refuse_invalid_states() {
    let mut resolved =
        LensReconcileResult::auto_resolved("resolved", LensReconcileContent::present(Vec::new()));
    resolved.file_methods = vec![ResolutionMethod::Manual];
    let error = resolved
        .validate()
        .expect_err("auto_resolved methods must be rejected");
    assert!(error.to_string().contains("forbids resolution methods"));

    let block = LensConflictBlock::new(
        "block-1",
        "base",
        "existing",
        "incoming",
        vec![ResolutionMethod::Manual],
    );
    assert!(
        LensReconcileResult::try_conflicted(
            "orphan block",
            LensReconcileContent::present(Vec::new()),
            vec![block],
            Vec::new(),
        )
        .is_err()
    );

    let mut invalid = LensReconcileResult::unsupported("unsupported");
    invalid.conflict = Some(LensReconcileContent::present(Vec::new()));
    assert!(serde_json::to_value(invalid).is_err());
}

#[test]
fn pins_require_strict_sha256_digests() {
    for vector in contract_negative_vectors().pins {
        assert!(
            serde_json::from_value::<LensPin>(vector.value).is_err(),
            "{}",
            vector.name
        );
    }
    assert!(LensPin::try_new("layrs.test", "1.0.0", "sha256:abc").is_err());
    assert!(
        LensPin::try_new(
            "layrs.test",
            "1.0.0",
            "sha256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        )
        .is_err()
    );

    let pin = serde_json::json!({
        "lensId": "layrs.test",
        "version": "1.0.0",
        "digest": "sha256:not-a-digest"
    });
    assert!(serde_json::from_value::<LensPin>(pin).is_err());

    let mut manifest = LensManifest::new(
        "layrs.test",
        "Test",
        "1.0.0",
        AnalyzerContract {
            supported_media_types: Vec::new(),
            file_extensions: Vec::new(),
            capabilities: Vec::new(),
        },
        ViewerContract::new("viewer", "Viewer", Vec::new(), Vec::new()),
    );
    manifest.digest = Some("present-but-invalid".to_string());
    assert!(manifest.pin().is_none());
    assert!(manifest.try_pin().is_err());
    assert!(serde_json::to_value(manifest).is_err());
}

#[test]
fn rust_bundle_validation_matches_shared_vectors() {
    let vectors: BundleValidationVectors = serde_json::from_str(include_str!(
        "../../../tests/fixtures/lenses/v1/bundle-validation.vectors.json"
    ))
    .expect("bundle validation vectors parse");

    for vector in vectors.paths {
        let mut manifest = golden_manifest();
        manifest
            .bundle
            .as_mut()
            .and_then(|bundle| bundle.entrypoints.reconcile.as_mut())
            .expect("reconcile entrypoint")
            .path = vector.value;
        assert_eq!(manifest.validate().is_ok(), vector.valid, "{}", vector.name);
    }
    for vector in vectors.quotas {
        let mut manifest = golden_manifest();
        manifest
            .bundle
            .as_mut()
            .and_then(|bundle| bundle.entrypoints.reconcile.as_mut())
            .expect("reconcile entrypoint")
            .resources
            .max_memory_bytes = vector.value;
        assert_eq!(manifest.validate().is_ok(), vector.valid, "{}", vector.name);
    }
}

/// Typed read then write of every shared document this SDK owns: unknown,
/// missing, renamed or reordered values change the result.
#[test]
fn rust_contract_matches_the_shared_golden_fixture() {
    fn round_trip<T: serde::de::DeserializeOwned + Serialize>(expected: &Value) -> T {
        let typed: T = serde_json::from_value(expected.clone()).expect("fixture is canonical");
        assert_eq!(&serde_json::to_value(&typed).expect("serializes"), expected);
        typed
    }
    let golden = golden_fixture();
    round_trip::<LensManifest>(&golden["manifest"]);
    let request: LensReconcileRequest = round_trip(&golden["reconcileInput"]);
    assert_eq!(request.existing.bytes, b"ours\n");
    assert_eq!(request.incoming.bytes, b"theirs\n");
    for state in ["autoResolved", "conflicted", "unsupported"] {
        round_trip::<LensPin>(&golden["reconcileResults"][state]["lens"]);
        round_trip::<LensReconcileResult>(&golden["reconcileResults"][state]["result"]);
    }
    let conflicted: LensReconcileResult =
        round_trip(&golden["reconcileResults"]["conflicted"]["result"]);
    assert_eq!(conflicted.blocks[0].ours, "ours\n");
    assert_eq!(conflicted.blocks[0].theirs, "theirs\n");
}

/// The constructors build the shared documents: a swapped side, label or
/// default differs from the fixture, which a round trip would not show.
#[test]
fn constructors_build_the_shared_golden_documents() {
    use ResolutionMethod::{Both, Existing, Incoming, Manual};
    fn text(value: &str) -> MetadataValue {
        MetadataValue::String(value.to_string())
    }
    let golden = golden_fixture();
    let expected = golden_manifest();

    let mut viewer = ViewerContract::new(
        "layrs.viewer.example.markdown",
        "MarkdownViewer",
        vec![PreviewKind::Text],
        vec![DiffKind::TextLines],
    );
    viewer.inspector_fields.push(InspectorField {
        key: "wordCount".to_string(),
        label: "Word count".to_string(),
        value_type: InspectorValueType::Number,
    });
    let mut manifest = LensManifest::new(
        "layrs.example.markdown",
        "Markdown",
        "1.2.3",
        expected.analyzer.clone(),
        viewer,
    )
    .with_digest(format!("sha256:{}", "a".repeat(64)));
    manifest.bundle = expected.bundle.clone();
    manifest.resolution_methods = ResolutionMethods {
        file: vec![Existing, Incoming],
        block: vec![Existing, Incoming, Both, Manual],
    };
    assert_eq!(serde_json::to_value(&manifest).unwrap(), golden["manifest"]);

    let side = |bytes: &str, digit: &str| {
        let hash = format!("sha256:{}", digit.repeat(64));
        LensReconcileSideContract::present(bytes.as_bytes().to_vec(), Some(hash))
    };
    let request = LensReconcileRequest::new(
        manifest.pin().expect("pinned manifest"),
        "docs/readme.md",
        Some("text/markdown".to_string()),
        side("base\n", "e"),
        side("ours\n", "f"),
        side("theirs\n", "1"),
        LensReconcileLabelsContract {
            existing: "Current layer".to_string(),
            incoming: "Incoming layer".to_string(),
        },
    );
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        golden["reconcileInput"]
    );

    let mut auto_resolved = LensReconcileResult::auto_resolved(
        "Existing and incoming content converge",
        LensReconcileContent::present(b"merged\n".to_vec()),
    );
    auto_resolved
        .fields
        .insert("strategy".to_string(), text("threeWay"));
    let segment = |kind, text: Option<&str>, block_id: Option<&str>| LensConflictSegment {
        kind,
        text: text.map(str::to_string),
        block_id: block_id.map(str::to_string),
    };
    let mut conflicted = LensReconcileResult::conflicted(
        "One text block requires resolution",
        LensReconcileContent::present(b"ours\n".to_vec()),
        vec![LensConflictBlock::new(
            "block-1",
            "base\n",
            "ours\n",
            "theirs\n",
            vec![Existing, Incoming, Both, Manual],
        )],
        vec![
            segment(LensConflictSegmentKind::Text, Some("before\n"), None),
            segment(LensConflictSegmentKind::Block, None, Some("block-1")),
            segment(LensConflictSegmentKind::Text, Some("after\n"), None),
        ],
    );
    conflicted.file_methods = vec![Existing, Incoming];
    conflicted
        .fields
        .insert("strategy".to_string(), text("textBlocks"));
    let mut unsupported = LensReconcileResult::unsupported("Lens cannot reconcile this media type");
    unsupported
        .fields
        .insert("reasonCode".to_string(), text("mediaType"));
    for (state, result) in [
        ("autoResolved", auto_resolved),
        ("conflicted", conflicted),
        ("unsupported", unsupported),
    ] {
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            golden["reconcileResults"][state]["result"],
            "{state}"
        );
    }
}

#[test]
fn canonical_schema_is_valid_json_with_expected_definitions() {
    let schema: Value = serde_json::from_str(include_str!(
        "../../../schemas/lenses/v1/lens-contract.schema.json"
    ))
    .expect("schema parses");

    assert_eq!(
        schema.get("$id").and_then(Value::as_str),
        Some("https://schemas.layrs.dev/lenses/v1/lens-contract.schema.json")
    );
    let definitions = schema
        .get("$defs")
        .and_then(Value::as_object)
        .expect("schema definitions");
    for name in [
        "lensManifest",
        "previewWindow",
        "diffWindow",
        "reconcileRequest",
        "reconcileResponse",
    ] {
        assert!(definitions.contains_key(name), "missing {name}");
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContractNegativeVectors {
    reconcile_sides: Vec<NamedValueVector>,
    reconcile_contents: Vec<NamedValueVector>,
    pins: Vec<NamedValueVector>,
}

#[derive(Deserialize)]
struct NamedValueVector {
    name: String,
    value: Value,
}

fn contract_negative_vectors() -> ContractNegativeVectors {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/lenses/v1/contract-negative.vectors.json"
    ))
    .expect("shared negative contract vectors parse")
}

fn golden_fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/lenses/v1/contract.golden.json"
    ))
    .expect("golden fixture parses")
}

fn golden_manifest() -> LensManifest {
    serde_json::from_value(golden_fixture()["manifest"].take()).expect("golden manifest")
}

#[derive(Debug, Deserialize)]
struct BundleValidationVectors {
    paths: Vec<BundlePathVector>,
    quotas: Vec<BundleQuotaVector>,
}

#[derive(Debug, Deserialize)]
struct BundlePathVector {
    name: String,
    value: String,
    valid: bool,
}

#[derive(Debug, Deserialize)]
struct BundleQuotaVector {
    name: String,
    value: u64,
    valid: bool,
}
