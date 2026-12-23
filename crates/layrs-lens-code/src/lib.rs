use layrs_lens_sdk::{
    AnalyzerContract, DiffKind, InspectorField, InspectorValueType, LensCapability, LensManifest,
    PreviewKind, ViewerContract,
};

pub const CODE_LENS_ID: &str = "layrs.code";
pub const CODE_LENS_VERSION: &str = "1.0.0";
pub const CODE_LENS_DIGEST: &str =
    "sha256:76b4b9f1179a6d105706684fbdbb05bf4b92a8ee367e8e7332dfed3410e74090";

/// Explicit three-way code reconciliation using exact UTF-8 lines (no AST or
/// lossy decoding). Hosts must enforce resource limits before calling it.
/// The legacy analysis manifest remains unchanged until all hosts migrate.
pub fn reconcile_code(
    input: layrs_lens_sdk::LensReconcileInput<'_>,
) -> layrs_lens_sdk::LensReconcileResult {
    layrs_lens_text::reconcile_text(input)
}

/// Opt-in manifest for the new reconciliation host. The host replaces the digest
/// with its verified implementation identity before publishing or executing it.
pub fn reconciliation_manifest() -> LensManifest {
    let mut result = manifest();
    result.version = "1.1.0".to_string();
    result.digest = None;
    result.analyzer.capabilities.push(LensCapability::Reconcile);
    result.resolution_methods = layrs_lens_text::resolution_methods();
    result
}

pub fn manifest() -> LensManifest {
    let mut viewer = ViewerContract::new(
        "layrs.viewer.code",
        "CodeArtifactViewer",
        vec![PreviewKind::Code],
        vec![DiffKind::TextLines],
    );
    viewer.inspector_fields = vec![
        InspectorField {
            key: "language".to_string(),
            label: "Language".to_string(),
            value_type: InspectorValueType::String,
        },
        InspectorField {
            key: "line_count".to_string(),
            label: "Lines".to_string(),
            value_type: InspectorValueType::Number,
        },
        InspectorField {
            key: "reference_count".to_string(),
            label: "References".to_string(),
            value_type: InspectorValueType::Number,
        },
    ];

    LensManifest::new(
        CODE_LENS_ID,
        "Code",
        CODE_LENS_VERSION,
        AnalyzerContract {
            supported_media_types: vec![
                "text/rust".to_string(),
                "text/typescript".to_string(),
                "text/javascript".to_string(),
                "text/css".to_string(),
                "text/html".to_string(),
                "application/json".to_string(),
                "application/toml".to_string(),
                "application/yaml".to_string(),
                "text/x-go".to_string(),
                "text/x-python".to_string(),
            ],
            file_extensions: code_extensions()
                .iter()
                .map(|extension| (*extension).to_string())
                .collect(),
            capabilities: vec![
                LensCapability::View,
                LensCapability::Diff,
                LensCapability::Metadata,
                LensCapability::Preview,
                LensCapability::References,
            ],
        },
        viewer,
    )
    .with_digest(CODE_LENS_DIGEST)
}

pub fn code_extensions() -> &'static [&'static str] {
    &[
        "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "json", "css", "html", "htm", "toml", "yaml",
        "yml", "py", "go", "java", "kt", "kts", "swift", "c", "h", "cc", "cpp", "cxx", "hpp", "cs",
        "php", "rb", "sh", "bash", "zsh", "ps1", "sql",
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use layrs_lens_sdk::LENS_CONTRACT_VERSION;

    #[test]
    fn manifest_matches_code_golden_contract_without_reconcile() {
        let manifest = manifest();
        let pin = manifest.pin().expect("built-in Lens pin");

        assert_eq!(manifest.contract_version, LENS_CONTRACT_VERSION);
        assert_eq!(manifest.id, CODE_LENS_ID);
        assert_eq!(manifest.version, CODE_LENS_VERSION);
        assert_eq!(manifest.digest.as_deref(), Some(CODE_LENS_DIGEST));
        assert_eq!(pin.lens_id, CODE_LENS_ID);
        assert_eq!(pin.version, CODE_LENS_VERSION);
        assert_eq!(pin.digest, CODE_LENS_DIGEST);
        assert_eq!(manifest.viewer.preview_kinds, vec![PreviewKind::Code]);
        assert_eq!(manifest.viewer.diff_kinds, vec![DiffKind::TextLines]);
        assert!(manifest.viewer.reconcile_statuses.is_empty());
        assert!(manifest.resolution_methods.file.is_empty());
        assert!(manifest.resolution_methods.block.is_empty());
        assert!(
            !manifest
                .analyzer
                .capabilities
                .contains(&LensCapability::Reconcile)
        );
        assert!(
            manifest
                .analyzer
                .file_extensions
                .contains(&"rs".to_string())
        );
    }
}
