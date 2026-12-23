use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

mod contract;
mod manifest_validation;
mod sha256;
mod validation;
mod wire;

pub use contract::*;
pub use manifest_validation::{
    MAX_PORTABLE_INTEGER, is_lens_id, is_semantic_version, validate_lens_id,
    validate_semantic_version,
};
pub use sha256::sha256_digest;
pub use validation::{LensContractValidationError, is_sha256_digest, validate_sha256_digest};

pub type MetadataMap = BTreeMap<String, MetadataValue>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LensManifest {
    #[serde(
        serialize_with = "manifest_validation::serialize_contract_version",
        deserialize_with = "manifest_validation::deserialize_contract_version"
    )]
    pub contract_version: String,
    #[serde(
        serialize_with = "manifest_validation::serialize_lens_id",
        deserialize_with = "manifest_validation::deserialize_lens_id"
    )]
    pub id: String,
    pub name: String,
    #[serde(
        serialize_with = "manifest_validation::serialize_semantic_version",
        deserialize_with = "manifest_validation::deserialize_semantic_version"
    )]
    pub version: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "validation::serialize_optional_sha256_digest",
        deserialize_with = "validation::deserialize_optional_sha256_digest"
    )]
    pub digest: Option<String>,
    pub analyzer: AnalyzerContract,
    pub viewer: ViewerContract,
    #[serde(default)]
    pub resolution_methods: ResolutionMethods,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<LensBundleContract>,
}

impl LensManifest {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        version: impl Into<String>,
        analyzer: AnalyzerContract,
        viewer: ViewerContract,
    ) -> Self {
        Self {
            contract_version: LENS_CONTRACT_VERSION.to_string(),
            id: id.into(),
            name: name.into(),
            version: version.into(),
            digest: None,
            analyzer,
            viewer,
            resolution_methods: ResolutionMethods::default(),
            bundle: None,
        }
    }

    pub fn with_digest(self, digest: impl Into<String>) -> Self {
        self.try_with_digest(digest)
            .expect("Lens manifest digest must be a valid sha256 digest")
    }

    pub fn try_with_digest(
        mut self,
        digest: impl Into<String>,
    ) -> Result<Self, LensContractValidationError> {
        let digest = digest.into();
        validate_sha256_digest(&digest)?;
        self.digest = Some(digest);
        Ok(self)
    }

    pub fn pin(&self) -> Option<LensPin> {
        self.try_pin().ok().flatten()
    }

    pub fn try_pin(&self) -> Result<Option<LensPin>, LensContractValidationError> {
        self.validate()?;
        self.digest
            .as_ref()
            .map(|digest| LensPin::try_new(&self.id, &self.version, digest))
            .transpose()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnalyzerContract {
    pub supported_media_types: Vec<String>,
    pub file_extensions: Vec<String>,
    pub capabilities: Vec<LensCapability>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LensCapability {
    View,
    Diff,
    Reconcile,
    Metadata,
    Preview,
    References,
    ProofRecipes,
    Custom(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResolutionMethods {
    pub file: Vec<ResolutionMethod>,
    pub block: Vec<ResolutionMethod>,
}

impl ResolutionMethods {
    pub fn block(methods: Vec<ResolutionMethod>) -> Self {
        Self {
            file: Vec::new(),
            block: methods,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResolutionScope {
    File,
    Block,
}

impl ResolutionScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Block => "block",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionMethod {
    Existing,
    Incoming,
    Both,
    Manual,
}

impl ResolutionMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Existing => "existing",
            Self::Incoming => "incoming",
            Self::Both => "both",
            Self::Manual => "manual",
        }
    }
}

impl fmt::Display for ResolutionMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub fn resolution_method_labels(methods: &[ResolutionMethod]) -> Vec<String> {
    methods
        .iter()
        .map(|method| method.as_str().to_string())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MetadataValue {
    String(String),
    Integer(i64),
    Unsigned(u64),
    Float(f64),
    Bool(bool),
    StringList(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewKind {
    Raw,
    Text,
    Code,
    Image,
    Custom(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffKind {
    TextLines,
    Binary,
    ImageMetadata,
    Custom(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileStatus {
    Unsupported,
    NeedsManualResolution,
    AutoResolvable,
}

impl ReconcileStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::NeedsManualResolution => "needs_manual_resolution",
            Self::AutoResolvable => "auto_resolvable",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LensReconcileSide<'a> {
    pub exists: bool,
    pub bytes: &'a [u8],
    pub content_hash: Option<&'a str>,
    pub size: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct LensReconcileInput<'a> {
    pub path: Option<&'a Path>,
    pub media_type: Option<&'a str>,
    pub base: LensReconcileSide<'a>,
    pub ours: LensReconcileSide<'a>,
    pub theirs: LensReconcileSide<'a>,
    pub ours_label: &'a str,
    pub theirs_label: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LensReconcileContent {
    pub exists: bool,
    pub bytes: Vec<u8>,
}

impl LensReconcileContent {
    pub fn present(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            exists: true,
            bytes: bytes.into(),
        }
    }

    pub fn absent() -> Self {
        Self {
            exists: false,
            bytes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LensReconcileResult {
    pub status: LensReconcileResultStatus,
    pub summary: String,
    pub resolved: Option<LensReconcileContent>,
    pub conflict: Option<LensReconcileContent>,
    pub file_methods: Vec<ResolutionMethod>,
    pub blocks: Vec<LensConflictBlock>,
    pub segments: Vec<LensConflictSegment>,
    pub fields: MetadataMap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LensReconcileResultStatus {
    AutoResolved,
    Conflicted,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LensConflictBlock {
    pub block_id: String,
    pub base: String,
    #[serde(rename = "existing")]
    pub ours: String,
    #[serde(rename = "incoming")]
    pub theirs: String,
    #[serde(
        rename = "resolutionMethods",
        serialize_with = "contract::serialize_block_methods",
        deserialize_with = "contract::deserialize_block_methods"
    )]
    pub methods: Vec<ResolutionMethod>,
    #[serde(skip)]
    pub supported_resolutions: Vec<String>,
}

impl LensConflictBlock {
    pub fn new(
        block_id: impl Into<String>,
        base: impl Into<String>,
        existing: impl Into<String>,
        incoming: impl Into<String>,
        methods: Vec<ResolutionMethod>,
    ) -> Self {
        Self {
            block_id: block_id.into(),
            base: base.into(),
            ours: existing.into(),
            theirs: incoming.into(),
            supported_resolutions: resolution_method_labels(&methods),
            methods,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LensConflictSegment {
    pub kind: LensConflictSegmentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LensConflictSegmentKind {
    Text,
    Block,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ViewerContract {
    pub viewer_id: String,
    pub schema_version: String,
    pub component: String,
    pub preview_kinds: Vec<PreviewKind>,
    pub diff_kinds: Vec<DiffKind>,
    pub reconcile_statuses: Vec<ReconcileStatus>,
    pub inspector_fields: Vec<InspectorField>,
}

impl ViewerContract {
    pub fn new(
        viewer_id: impl Into<String>,
        component: impl Into<String>,
        preview_kinds: Vec<PreviewKind>,
        diff_kinds: Vec<DiffKind>,
    ) -> Self {
        Self {
            viewer_id: viewer_id.into(),
            schema_version: "layrs.viewer.v1".to_string(),
            component: component.into(),
            preview_kinds,
            diff_kinds,
            reconcile_statuses: Vec::new(),
            inspector_fields: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InspectorField {
    pub key: String,
    pub label: String,
    pub value_type: InspectorValueType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectorValueType {
    String,
    Number,
    Boolean,
    StringList,
}

#[cfg(test)]
mod tests;
