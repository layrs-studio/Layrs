use super::*;
use layrs_lens_sdk::{LensConflictSegmentKind, LensReconcileResult};
use layrs_lens_text::{Block, Piece, is_text};
use std::ops::Range;

/// A version of the file of a Conflict, under the ID of its term.
pub(in crate::graph_merge) struct Version<'a> {
    pub term: String,
    pub text: FileBytes<'a>,
}

/// The Conflict `whole` by blocks, with the contents that it names. `None` when
/// it would have more blocks than `most` or something else than UTF-8 texts, or
/// does not tell which executable bit the result has.
pub(in crate::graph_merge) fn in_blocks(
    whole: &PlannedConflict,
    pieces: &[Piece],
    base: Option<Version>,
    sides: [Version; 2],
    most: usize,
) -> MergeResult<Option<(PlannedConflict, Fragments)>> {
    let conflicts = pieces.iter().filter(|p| matches!(p, Piece::Conflict(_)));
    let is_utf8 =
        |version: &Version| is_text(&version.text) && std::str::from_utf8(&version.text).is_ok();
    if conflicts.count() > most || !base.iter().chain(&sides).all(is_utf8) {
        return Ok(None);
    }
    let Some(Originals { executable, .. }) = Originals::try_of(&whole.0)? else {
        return Ok(None);
    };
    let mut output = whole.0.clone();
    let placement = output["placements"][0]["placementId"].clone();
    let mut fragments = Fragments::new();
    let (mut blocks, mut segments) = (vec![], vec![]);
    let mut pieces = pieces.iter().peekable();
    loop {
        let mut merged = vec![];
        while let Some(Piece::Merged { side, lines }) = pieces.peek() {
            merged.extend_from_slice(&sides[*side].text[lines.clone()]);
            pieces.next();
        }
        if !merged.is_empty() {
            let id = FileId::from_bytes(&merged);
            segments.push(json!({"kind":"content", "objectId":id}));
            fragments.insert(id, merged);
        }
        let Some(Piece::Conflict(block)) = pieces.next() else {
            break;
        };
        let mut spans = vec![];
        let mut fragment = |(version, lines): (&Version, &Range<usize>)| {
            let bytes = &version.text[lines.clone()];
            let id = FileId::from_bytes(bytes);
            let value = json!({"kind":"file", "objectId":id, "executable":executable});
            fragments.insert(id, bytes.to_vec());
            spans
                .push(json!({"termId":version.term, "startByte":lines.start, "endByte":lines.end}));
            json!({"termId":version.term, "value":value})
        };
        let replaced = base.as_ref().zip(block.base.as_ref());
        let base_values: Vec<_> = replaced.into_iter().map(&mut fragment).collect();
        let written = sides.iter().zip(&block.sides);
        let mut side_values: Vec<_> = written.map(&mut fragment).collect();
        for terms in [&mut side_values, &mut spans] {
            terms.sort_by(|a, b| a["termId"].as_str().cmp(&b["termId"].as_str()));
        }
        let mut block = json!({
            "baseValues":base_values,
            "sideValues":side_values,
            "supportedMethods":["manual","select_term"],
            "occurrenceAnchor":{"kind":"text", "placementId":placement, "spans":spans},
            "resolution":null
        });
        let id = block_id(&output, &block)?;
        block["blockId"] = json!(id);
        blocks.push(block);
        segments.push(json!({"kind":"block", "blockId":id}));
    }
    blocks.sort_by(|a, b| a["blockId"].as_str().cmp(&b["blockId"].as_str()));
    output["kind"] = json!("content");
    output["blocks"] = json!(blocks);
    output["segments"] = json!(segments);
    reidentify(&mut output)?;
    let conflict =
        PlannedConflict::from_canonical_bytes(&canonical_json(&output).map_err(invalid)?)?;
    Ok(Some((conflict, fragments)))
}

/// The pieces of what a Lens answered for a base and two sides. `None` unless its
/// texts are theirs, one after the other: a search would not tell equal ones apart.
pub(in crate::graph_merge) fn lens_pieces(
    result: &LensReconcileResult,
    versions: [&[u8]; 3],
) -> Option<Vec<Piece>> {
    let mut at = [0; 3];
    let mut used = BTreeSet::new();
    let mut pieces = vec![];
    for segment in &result.segments {
        let block = match segment.kind {
            LensConflictSegmentKind::Text => None,
            LensConflictSegmentKind::Block => {
                let id = segment.block_id.as_deref().filter(|id| used.insert(*id))?;
                Some(result.blocks.iter().find(|block| block.block_id == id)?)
            }
        };
        let texts = match block {
            Some(block) => [&block.base, &block.ours, &block.theirs].map(|text| text.as_str()),
            None => [segment.text.as_deref()?; 3],
        };
        let mut lines = [0..0, 0..0, 0..0];
        for version in 0..3 {
            let end = at[version] + texts[version].len();
            lines[version] = std::mem::replace(&mut at[version], end)..end;
            if versions[version].get(lines[version].clone())? != texts[version].as_bytes() {
                return None;
            }
        }
        let [base, ours, theirs] = lines;
        pieces.push(match block {
            Some(_) => Piece::Conflict(Block {
                base: Some(base),
                sides: [ours, theirs],
            }),
            None => Piece::Merged {
                side: 0,
                lines: ours,
            },
        });
    }
    let all = !used.is_empty() && used.len() == result.blocks.len();
    (all && at == versions.map(<[u8]>::len)).then_some(pieces)
}
