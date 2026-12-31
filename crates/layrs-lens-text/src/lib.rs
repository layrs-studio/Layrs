mod diff;
mod merge;
pub use merge::{Block, Piece, changed_lines, changes_touch, is_text, mark, marker_end, merge};

/// The sources of `merge`, for who records what merged a text: the manifest has the
/// exact version of the library that it calls.
pub const SOURCES: [&str; 3] = [
    include_str!("diff.rs"),
    include_str!("merge.rs"),
    include_str!("../Cargo.toml"),
];

use layrs_lens_sdk::{
    AnalyzerContract, DiffKind, InspectorField, InspectorValueType, LensCapability,
    LensConflictBlock, LensConflictSegment, LensConflictSegmentKind, LensManifest,
    LensReconcileContent, LensReconcileInput, LensReconcileResult, PreviewKind, ResolutionMethod,
    ResolutionMethods, ViewerContract,
};
use std::ops::Range;

pub const TEXT_LENS_ID: &str = "layrs.text";
pub const TEXT_LENS_VERSION: &str = "1.0.0";
pub const TEXT_LENS_DIGEST: &str =
    "sha256:3ecc8843e714891f6a6ef9c899372e361fdaab0befa91f291e90bbcc412586f7";

pub fn manifest() -> LensManifest {
    let mut viewer = ViewerContract::new(
        "layrs.viewer.text",
        "TextArtifactViewer",
        vec![PreviewKind::Text],
        vec![DiffKind::TextLines],
    );
    viewer.inspector_fields = vec![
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
        InspectorField {
            key: "utf8_lossy".to_string(),
            label: "UTF-8 lossy".to_string(),
            value_type: InspectorValueType::Boolean,
        },
    ];

    let mut manifest = LensManifest::new(
        TEXT_LENS_ID,
        "Text",
        TEXT_LENS_VERSION,
        AnalyzerContract {
            supported_media_types: vec!["text/plain".to_string(), "text/markdown".to_string()],
            file_extensions: vec![
                "txt".to_string(),
                "md".to_string(),
                "markdown".to_string(),
                "rst".to_string(),
                "log".to_string(),
            ],
            capabilities: vec![
                LensCapability::View,
                LensCapability::Diff,
                LensCapability::Reconcile,
                LensCapability::Metadata,
                LensCapability::Preview,
                LensCapability::References,
            ],
        },
        viewer,
    )
    .with_digest(TEXT_LENS_DIGEST);
    manifest.resolution_methods = resolution_methods();
    manifest
}

pub fn resolution_methods() -> ResolutionMethods {
    ResolutionMethods::block(text_block_resolution_methods())
}

/// Lines of the base, and what one side holds in their place.
struct TextChangeRange<'a> {
    base_start: usize,
    base_end: usize,
    replacement: &'a [&'a str],
}

pub fn reconcile_text(input: LensReconcileInput<'_>) -> LensReconcileResult {
    if same_side(input.ours, input.theirs) {
        return LensReconcileResult::auto_resolved(
            "Text sides are identical",
            content_from_side(input.ours),
        );
    }
    if same_side(input.base, input.ours) {
        return LensReconcileResult::auto_resolved(
            "Existing text is unchanged; taking incoming",
            content_from_side(input.theirs),
        );
    }
    if same_side(input.base, input.theirs) {
        return LensReconcileResult::auto_resolved(
            "Incoming text is unchanged; keeping existing",
            content_from_side(input.ours),
        );
    }
    if !input.base.exists || !input.ours.exists || !input.theirs.exists {
        return LensReconcileResult::unsupported(
            "Text delete/modify conflicts require explicit resolution",
        );
    }
    let Ok(base) = std::str::from_utf8(input.base.bytes) else {
        return LensReconcileResult::unsupported("Base text is not valid UTF-8");
    };
    let Ok(ours) = std::str::from_utf8(input.ours.bytes) else {
        return LensReconcileResult::unsupported("Existing text is not valid UTF-8");
    };
    let Ok(theirs) = std::str::from_utf8(input.theirs.bytes) else {
        return LensReconcileResult::unsupported("Incoming text is not valid UTF-8");
    };

    let [base, ours, theirs] =
        [base, ours, theirs].map(|text| text.split_inclusive('\n').collect::<Vec<_>>());
    let changes = [&ours, &theirs].map(|side| text_change_ranges(&base, side));
    let labels = [input.ours_label, input.theirs_label];
    TextMerge::new(&base, labels).run([&changes[0], &changes[1]])
}

/// The merged text up to `cursor`, a line of the base.
struct TextMerge<'a> {
    base: &'a [&'a str],
    labels: [&'a str; 2],
    cursor: usize,
    merged: String,
    segments: Vec<LensConflictSegment>,
    blocks: Vec<LensConflictBlock>,
}

impl<'a> TextMerge<'a> {
    fn new(base: &'a [&'a str], labels: [&'a str; 2]) -> Self {
        Self {
            base,
            labels,
            cursor: 0,
            merged: String::new(),
            segments: Vec::new(),
            blocks: Vec::new(),
        }
    }

    fn run(mut self, [mut ours, mut theirs]: [&[TextChangeRange]; 2]) -> LensReconcileResult {
        let ends_before = |change: &TextChangeRange, other: Option<&TextChangeRange>| {
            other.is_none_or(|other| change.base_end <= other.base_start)
        };
        loop {
            match (ours, theirs) {
                ([change, rest @ ..], _) if ends_before(change, theirs.first()) => {
                    self.take(change);
                    ours = rest;
                }
                (_, [change, rest @ ..]) if ends_before(change, ours.first()) => {
                    self.take(change);
                    theirs = rest;
                }
                ([_, ..], [_, ..]) => [ours, theirs] = self.join([ours, theirs]),
                _ => break,
            }
        }
        self.keep_base_until(self.base.len());
        let content = LensReconcileContent::present(self.merged.into_bytes());
        if self.blocks.is_empty() {
            return LensReconcileResult::auto_resolved(
                "Text auto-merged without conflicts",
                content,
            );
        }
        LensReconcileResult::conflicted(
            format!("Text merge has {} unresolved block(s)", self.blocks.len()),
            content,
            self.blocks,
            self.segments,
        )
    }

    fn keep_base_until(&mut self, line: usize) {
        self.push_text(self.base[self.cursor..line].concat());
        self.cursor = line;
    }

    /// Takes a change that the other side does not touch.
    fn take(&mut self, change: &TextChangeRange) {
        self.keep_base_until(change.base_start);
        self.push_text(change.replacement.concat());
        self.cursor = change.base_end;
    }

    /// Merges the region of the first changes, which touch, with every change
    /// that touches it in turn. Returns the changes after it.
    fn join<'c>(
        &mut self,
        sides: [&'c [TextChangeRange<'c>]; 2],
    ) -> [&'c [TextChangeRange<'c>]; 2] {
        let start = sides[0][0].base_start.min(sides[1][0].base_start);
        let mut end = start;
        let mut taken = [0, 0];
        loop {
            let before = taken;
            for (changes, taken) in sides.iter().zip(&mut taken) {
                while let Some(change) = changes.get(*taken).filter(|c| c.base_start <= end) {
                    end = end.max(change.base_end);
                    *taken += 1;
                }
            }
            if taken == before {
                break;
            }
        }
        self.keep_base_until(start);
        let [ours, theirs] =
            [0, 1].map(|side| changed_region(self.base, start..end, &sides[side][..taken[side]]));
        if ours == theirs {
            self.push_text(ours);
        } else {
            self.push_conflict(self.base[start..end].concat(), ours, theirs);
        }
        self.cursor = end;
        [0, 1].map(|side| &sides[side][taken[side]..])
    }

    fn push_text(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        self.merged.push_str(&text);
        self.segments.push(LensConflictSegment {
            kind: LensConflictSegmentKind::Text,
            text: Some(text),
            block_id: None,
        });
    }

    fn push_conflict(&mut self, base: String, ours: String, theirs: String) {
        let [ours_label, theirs_label] = self.labels;
        let line_end = |text: &str| {
            if text.is_empty() || text.ends_with('\n') {
                ""
            } else {
                "\n"
            }
        };
        self.merged.push_str(&format!(
            "<<<<<<< target:{ours_label}\n{ours}{}=======\n{theirs}{}>>>>>>> source:{theirs_label}\n",
            line_end(&ours),
            line_end(&theirs),
        ));
        let block_id = format!("block-{}", self.blocks.len() + 1);
        self.segments.push(LensConflictSegment {
            kind: LensConflictSegmentKind::Block,
            text: None,
            block_id: Some(block_id.clone()),
        });
        let methods = text_block_resolution_methods();
        self.blocks.push(LensConflictBlock::new(
            block_id, base, ours, theirs, methods,
        ));
    }
}

/// `region` of the base as one side holds it, `changes` being all its changes
/// there, in order.
fn changed_region(base: &[&str], region: Range<usize>, changes: &[TextChangeRange]) -> String {
    let mut text = String::new();
    let mut cursor = region.start;
    for change in changes {
        text.extend(base[cursor..change.base_start].iter().copied());
        text.extend(change.replacement.iter().copied());
        cursor = change.base_end;
    }
    text.extend(base[cursor..region.end].iter().copied());
    text
}

fn same_side(
    left: layrs_lens_sdk::LensReconcileSide<'_>,
    right: layrs_lens_sdk::LensReconcileSide<'_>,
) -> bool {
    left.exists == right.exists && (!left.exists || left.bytes == right.bytes)
}

fn content_from_side(side: layrs_lens_sdk::LensReconcileSide<'_>) -> LensReconcileContent {
    if side.exists {
        LensReconcileContent::present(side.bytes.to_vec())
    } else {
        LensReconcileContent::absent()
    }
}

fn text_block_resolution_methods() -> Vec<ResolutionMethod> {
    vec![
        ResolutionMethod::Existing,
        ResolutionMethod::Incoming,
        ResolutionMethod::Both,
        ResolutionMethod::Manual,
    ]
}

/// What `variant` changes, in the order of the base. Two ranges never touch.
fn text_change_ranges<'a>(base: &[&str], variant: &'a [&'a str]) -> Vec<TextChangeRange<'a>> {
    if base == variant {
        return Vec::new();
    }
    let Some(matches) = lcs_line_matches(base, variant) else {
        return vec![TextChangeRange {
            base_start: 0,
            base_end: base.len(),
            replacement: variant,
        }];
    };
    let mut ranges = Vec::new();
    let mut base_cursor = 0usize;
    let mut variant_cursor = 0usize;

    for (base_match, variant_match) in matches
        .into_iter()
        .chain(std::iter::once((base.len(), variant.len())))
    {
        if base_cursor != base_match || variant_cursor != variant_match {
            ranges.push(TextChangeRange {
                base_start: base_cursor,
                base_end: base_match,
                replacement: &variant[variant_cursor..variant_match],
            });
        }
        base_cursor = base_match.saturating_add(1);
        variant_cursor = variant_match.saturating_add(1);
    }

    ranges
}

fn lcs_line_matches(base: &[&str], variant: &[&str]) -> Option<Vec<(usize, usize)>> {
    const MAX_LCS_CELLS: usize = 4_000_000;
    let cells = base.len().saturating_add(1) * variant.len().saturating_add(1);
    if cells > MAX_LCS_CELLS {
        return None;
    }
    let width = variant.len() + 1;
    let mut table = vec![0usize; (base.len() + 1) * width];
    for base_index in (0..base.len()).rev() {
        for variant_index in (0..variant.len()).rev() {
            let index = base_index * width + variant_index;
            table[index] = if base[base_index] == variant[variant_index] {
                table[(base_index + 1) * width + variant_index + 1] + 1
            } else {
                table[(base_index + 1) * width + variant_index]
                    .max(table[base_index * width + variant_index + 1])
            };
        }
    }

    let mut matches = Vec::new();
    let mut base_index = 0usize;
    let mut variant_index = 0usize;
    while base_index < base.len() && variant_index < variant.len() {
        if base[base_index] == variant[variant_index] {
            matches.push((base_index, variant_index));
            base_index += 1;
            variant_index += 1;
        } else if table[(base_index + 1) * width + variant_index]
            >= table[base_index * width + variant_index + 1]
        {
            base_index += 1;
        } else {
            variant_index += 1;
        }
    }
    Some(matches)
}

#[cfg(test)]
mod tests;
