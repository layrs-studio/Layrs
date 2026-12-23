use layrs_lens_sdk::{
    AnalyzerContract, DiffKind, InspectorField, InspectorValueType, LensCapability,
    LensConflictBlock, LensConflictSegment, LensConflictSegmentKind, LensManifest,
    LensReconcileContent, LensReconcileInput, LensReconcileResult, PreviewKind, ResolutionMethod,
    ResolutionMethods, ViewerContract,
};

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

#[derive(Clone)]
struct TextChangeRange {
    base_start: usize,
    base_end: usize,
    replacement: Vec<String>,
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

    let Ok(base_text) = side_text(input.base.bytes, input.base.exists) else {
        return LensReconcileResult::unsupported("Base text is not valid UTF-8");
    };
    let Ok(ours_text) = side_text(input.ours.bytes, input.ours.exists) else {
        return LensReconcileResult::unsupported("Existing text is not valid UTF-8");
    };
    let Ok(theirs_text) = side_text(input.theirs.bytes, input.theirs.exists) else {
        return LensReconcileResult::unsupported("Incoming text is not valid UTF-8");
    };

    let base_lines = split_text_lines(base_text);
    let ours_lines = split_text_lines(ours_text);
    let theirs_lines = split_text_lines(theirs_text);
    let ours_changes = text_change_ranges(&base_lines, &ours_lines);
    let theirs_changes = text_change_ranges(&base_lines, &theirs_lines);
    let mut blocks = Vec::new();
    let mut merged = Vec::new();
    let mut segments = Vec::new();
    let mut base_index = 0usize;
    let mut ours_index = 0usize;
    let mut theirs_index = 0usize;

    while ours_index < ours_changes.len() || theirs_index < theirs_changes.len() {
        let next_ours = ours_changes.get(ours_index);
        let next_theirs = theirs_changes.get(theirs_index);
        match (next_ours, next_theirs) {
            (Some(ours_change), Some(theirs_change))
                if ours_change.base_end <= theirs_change.base_start =>
            {
                append_plain_lines_segment(
                    &mut merged,
                    &mut segments,
                    &base_lines,
                    base_index,
                    ours_change.base_start,
                );
                append_plain_text_segment(
                    &mut merged,
                    &mut segments,
                    join_lines(&ours_change.replacement),
                );
                base_index = ours_change.base_end;
                ours_index += 1;
            }
            (Some(ours_change), Some(theirs_change))
                if theirs_change.base_end <= ours_change.base_start =>
            {
                append_plain_lines_segment(
                    &mut merged,
                    &mut segments,
                    &base_lines,
                    base_index,
                    theirs_change.base_start,
                );
                append_plain_text_segment(
                    &mut merged,
                    &mut segments,
                    join_lines(&theirs_change.replacement),
                );
                base_index = theirs_change.base_end;
                theirs_index += 1;
            }
            (Some(_), Some(_)) => {
                let start = next_ours
                    .map(|change| change.base_start)
                    .into_iter()
                    .chain(next_theirs.map(|change| change.base_start))
                    .min()
                    .unwrap_or(base_index);
                let mut end = start;
                let mut ours_group = Vec::new();
                let mut theirs_group = Vec::new();
                loop {
                    let mut advanced = false;
                    while let Some(change) = ours_changes.get(ours_index) {
                        if change.base_start <= end {
                            end = end.max(change.base_end);
                            ours_group.push(change.clone());
                            ours_index += 1;
                            advanced = true;
                        } else {
                            break;
                        }
                    }
                    while let Some(change) = theirs_changes.get(theirs_index) {
                        if change.base_start <= end {
                            end = end.max(change.base_end);
                            theirs_group.push(change.clone());
                            theirs_index += 1;
                            advanced = true;
                        } else {
                            break;
                        }
                    }
                    if !advanced {
                        break;
                    }
                }

                append_plain_lines_segment(
                    &mut merged,
                    &mut segments,
                    &base_lines,
                    base_index,
                    start,
                );
                let base_text = join_lines(&base_lines[start..end]);
                let ours_text = apply_text_changes_to_region(&base_lines, start, end, &ours_group);
                let theirs_text =
                    apply_text_changes_to_region(&base_lines, start, end, &theirs_group);
                if ours_text == theirs_text {
                    append_plain_text_segment(&mut merged, &mut segments, ours_text);
                } else {
                    let block_id = format!("block-{}", blocks.len() + 1);
                    append_conflict_marker(
                        &mut merged,
                        input.ours_label,
                        input.theirs_label,
                        &ours_text,
                        &theirs_text,
                    );
                    segments.push(LensConflictSegment {
                        kind: LensConflictSegmentKind::Block,
                        text: None,
                        block_id: Some(block_id.clone()),
                    });
                    blocks.push(LensConflictBlock::new(
                        block_id,
                        base_text,
                        ours_text,
                        theirs_text,
                        text_block_resolution_methods(),
                    ));
                }
                base_index = end;
            }
            (Some(ours_change), None) => {
                append_plain_lines_segment(
                    &mut merged,
                    &mut segments,
                    &base_lines,
                    base_index,
                    ours_change.base_start,
                );
                append_plain_text_segment(
                    &mut merged,
                    &mut segments,
                    join_lines(&ours_change.replacement),
                );
                base_index = ours_change.base_end;
                ours_index += 1;
            }
            (None, Some(theirs_change)) => {
                append_plain_lines_segment(
                    &mut merged,
                    &mut segments,
                    &base_lines,
                    base_index,
                    theirs_change.base_start,
                );
                append_plain_text_segment(
                    &mut merged,
                    &mut segments,
                    join_lines(&theirs_change.replacement),
                );
                base_index = theirs_change.base_end;
                theirs_index += 1;
            }
            (None, None) => break,
        }
    }

    append_plain_lines_segment(
        &mut merged,
        &mut segments,
        &base_lines,
        base_index,
        base_lines.len(),
    );
    let merged_text = join_lines(&merged);
    if blocks.is_empty() {
        return LensReconcileResult::auto_resolved(
            "Text auto-merged without conflicts",
            LensReconcileContent::present(merged_text.into_bytes()),
        );
    }

    LensReconcileResult::conflicted(
        format!("Text merge has {} unresolved block(s)", blocks.len()),
        LensReconcileContent::present(merged_text.into_bytes()),
        blocks,
        segments,
    )
}

fn side_text(bytes: &[u8], exists: bool) -> Result<&str, std::str::Utf8Error> {
    if exists {
        std::str::from_utf8(bytes)
    } else {
        Ok("")
    }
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

fn split_text_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split_inclusive('\n')
        .map(ToString::to_string)
        .collect()
}

fn append_base_lines(output: &mut Vec<String>, base: &[String], start: usize, end: usize) {
    if start < end {
        output.extend(base[start..end].iter().cloned());
    }
}

fn append_plain_lines_segment(
    output: &mut Vec<String>,
    segments: &mut Vec<LensConflictSegment>,
    base: &[String],
    start: usize,
    end: usize,
) {
    append_plain_text_segment(output, segments, join_lines(&base[start..end]));
}

fn append_plain_text_segment(
    output: &mut Vec<String>,
    segments: &mut Vec<LensConflictSegment>,
    text: String,
) {
    if text.is_empty() {
        return;
    }
    output.push(text.clone());
    segments.push(LensConflictSegment {
        kind: LensConflictSegmentKind::Text,
        text: Some(text),
        block_id: None,
    });
}

fn append_conflict_marker(
    output: &mut Vec<String>,
    ours_label: &str,
    theirs_label: &str,
    ours: &str,
    theirs: &str,
) {
    output.push(format!("<<<<<<< target:{ours_label}\n"));
    output.push(ensure_trailing_newline(ours));
    output.push("=======\n".to_string());
    output.push(ensure_trailing_newline(theirs));
    output.push(format!(">>>>>>> source:{theirs_label}\n"));
}

fn ensure_trailing_newline(text: &str) -> String {
    if text.is_empty() || text.ends_with('\n') {
        text.to_string()
    } else {
        format!("{text}\n")
    }
}

fn join_lines(lines: &[String]) -> String {
    lines.concat()
}

fn apply_text_changes_to_region(
    base: &[String],
    start: usize,
    end: usize,
    changes: &[TextChangeRange],
) -> String {
    let mut output = Vec::new();
    let mut cursor = start;
    let mut ordered = changes.to_vec();
    ordered.sort_by_key(|change| (change.base_start, change.base_end));
    for change in ordered {
        append_base_lines(&mut output, base, cursor, change.base_start);
        output.extend(change.replacement);
        cursor = change.base_end;
    }
    append_base_lines(&mut output, base, cursor, end);
    join_lines(&output)
}

fn text_change_ranges(base: &[String], variant: &[String]) -> Vec<TextChangeRange> {
    if base == variant {
        return Vec::new();
    }
    let Some(matches) = lcs_line_matches(base, variant) else {
        return vec![TextChangeRange {
            base_start: 0,
            base_end: base.len(),
            replacement: variant.to_vec(),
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
                replacement: variant[variant_cursor..variant_match].to_vec(),
            });
        }
        base_cursor = base_match.saturating_add(1);
        variant_cursor = variant_match.saturating_add(1);
    }

    ranges
}

fn lcs_line_matches(base: &[String], variant: &[String]) -> Option<Vec<(usize, usize)>> {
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
