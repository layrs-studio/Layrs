use super::*;
use serde::{Deserialize, Serialize};

/// The longest text shown with markers: what a resolution takes back.
const MARKED_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(
    tag = "method",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum BlockResolutionChoice {
    SelectTerm {
        term: ObjectId,
    },
    Manual {
        text: String,
        source_term_ids: Vec<ObjectId>,
    },
}

impl NativeWorkspace {
    pub fn preview_block_resolution(
        &self,
        layer: &str,
        conflict: ConflictId,
        block: ObjectId,
        choice: BlockResolutionChoice,
    ) -> Result<NativeResolutionPreview> {
        let choice = match choice {
            BlockResolutionChoice::SelectTerm { term } => {
                graph_merge::ConflictBlockResolution::SelectTerm(term)
            }
            BlockResolutionChoice::Manual {
                text,
                source_term_ids,
            } => {
                if text.len() > 1024 * 1024 {
                    return Err(NativeClientError::InvalidState(
                        "manual block exceeds 1 MiB",
                    ));
                }
                graph_merge::ConflictBlockResolution::Manual {
                    bytes: text.into_bytes(),
                    source_term_ids,
                }
            }
        };
        self.preview_conflict_blocks(
            &self.layer_named(layer)?,
            &BTreeMap::from([(conflict, BTreeMap::from([(block, choice)]))]),
            GraphMergeLimits::default(),
        )
    }

    /// A display reads exact admitted fragment bytes, never a truncated slice.
    pub fn conflict_block_variant(
        &self,
        layer: &LayerId,
        conflict: &ConflictId,
        block: &ObjectId,
        term: &ObjectId,
    ) -> Result<serde_json::Value> {
        self.with_conflict(layer, conflict, |conflict, input| {
            let block_value = conflict.document()["blocks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["blockId"].as_str() == Some(block.as_str()))
                .ok_or(NativeClientError::Missing("Conflict block"))?;
            let value = block_value["baseValues"]
                .as_array()
                .unwrap()
                .iter()
                .chain(block_value["sideValues"].as_array().unwrap())
                .find(|v| v["termId"].as_str() == Some(term.as_str()))
                .ok_or(NativeClientError::Missing("Conflict block term"))?;
            let id = FileId::parse(value["value"]["objectId"].as_str().unwrap())?;
            let bytes = input.files.read(&id)?;
            if bytes.len() > 1024 * 1024 {
                return Err(NativeClientError::InvalidState(
                    "block display exceeds 1 MiB",
                ));
            }
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| NativeClientError::InvalidState("block is not UTF-8"))?;
            Ok(
                serde_json::json!({"text":text,"byteLength":bytes.len(),"blockId":block,"termId":term}),
            )
        })
    }

    /// The merged text of a Conflict by blocks, with the versions of each open
    /// block between markers that name their Layers.
    pub fn conflict_text(
        &self,
        layer: &LayerId,
        conflict: &ConflictId,
    ) -> Result<serde_json::Value> {
        self.with_conflict(layer, conflict, |planned, input| {
            let document = planned.document();
            let names = self.conflict_side_names(layer, [document])?;
            if document["blocks"].as_array().is_none_or(Vec::is_empty) {
                return Err(NativeClientError::Refused(
                    "this conflict has no blocks: name one of its versions".into(),
                ));
            }
            let text = planned
                .marked_text(
                    &input.objects.files,
                    Some(&input.files),
                    &names,
                    MARKED_BYTES,
                )
                .map_err(merge_error)?;
            let text = String::from_utf8(text).map_err(merge_error)?;
            let path = &document["placements"][0]["path"];
            Ok(serde_json::json!({"conflictId":conflict,"path":path,"text":text}))
        })
    }

    /// Reads a Conflict that the Layer holds.
    fn with_conflict<T>(
        &self,
        layer: &LayerId,
        conflict: &ConflictId,
        read: impl FnOnce(&graph_merge::PlannedConflict, &NativeMergeInput) -> Result<T>,
    ) -> Result<T> {
        if !self
            .layer_conflicts(layer)?
            .iter()
            .any(|d| d["conflictId"].as_str() == Some(conflict.as_str()))
        {
            return Err(NativeClientError::Missing("active Layer conflict"));
        }
        let state = self.state()?;
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let input = load_objects(
            &reader,
            state.space.id(),
            layer_heads(&state, layer)?.to_vec(),
            TreeScope::Heads,
            GraphMergeLimits::default(),
        )?;
        let objects = &input.objects;
        let conflict = objects
            .conflicts
            .get(conflict)
            .ok_or(NativeClientError::Missing("Conflict"))?;
        conflict
            .validate_payload(&objects.files, Some(&input.files))
            .map_err(merge_error)?;
        read(conflict, &input)
    }
}
