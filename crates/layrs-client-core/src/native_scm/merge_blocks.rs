use super::*;
use serde::{Deserialize, Serialize};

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
        self.with_conflict(layer, conflict, |conflict, files| {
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
            let bytes = files.text(&id).map_err(merge_error)?;
            if bytes.len() > 1024 * 1024 {
                return Err(NativeClientError::InvalidState(
                    "block display exceeds 1 MiB",
                ));
            }
            let text = std::str::from_utf8(&bytes).map_err(merge_error)?;
            Ok(
                serde_json::json!({"text":text,"byteLength":bytes.len(),"blockId":block,"termId":term}),
            )
        })
    }

    /// The version that a term of a Conflict has, with its text unless it is too long
    /// to show, or is none.
    pub fn conflict_variant(
        &self,
        layer: &LayerId,
        conflict: &ConflictId,
        term: &ObjectId,
    ) -> Result<serde_json::Value> {
        self.with_conflict(layer, conflict, |planned, files| {
            let (path, value, file) = version(planned.document(), term)?;
            let mut variant = serde_json::json!({
                "conflictId":conflict, "termId":term, "path":path, "value":value, "text":null
            });
            if let Some(file) = file {
                let length = files.length(&file).map_err(merge_error)?;
                variant["byteLength"] = length.into();
                if length <= 1024 * 1024 {
                    let bytes = files.get(&file, "version").map_err(merge_error)?;
                    let text = std::str::from_utf8(&bytes).ok();
                    variant["text"] = text.filter(|text| !text.contains('\0')).into();
                }
            }
            Ok(variant)
        })
    }

    /// The bytes of the file that a term of a Conflict has.
    pub fn conflict_file(
        &self,
        layer: &LayerId,
        conflict: &ConflictId,
        term: &ObjectId,
    ) -> Result<Vec<u8>> {
        self.with_conflict(layer, conflict, |planned, files| {
            let (.., file) = version(planned.document(), term)?;
            let file =
                file.ok_or_else(|| NativeClientError::Refused("this version is no file".into()))?;
            Ok(files.get(&file, "version").map_err(merge_error)?.to_vec())
        })
    }

    /// The merged text of a Conflict by blocks, with the versions of each open block
    /// between markers that name their Layers, or else their Steps. That of the folder
    /// is the first.
    pub fn conflict_text(
        &self,
        layer: &LayerId,
        conflict: &ConflictId,
    ) -> Result<serde_json::Value> {
        self.with_conflict(layer, conflict, |planned, files| {
            let document = planned.document();
            if document["blocks"].as_array().is_none_or(Vec::is_empty) {
                return Err(NativeClientError::Refused(
                    "this conflict has no blocks: name one of its versions".into(),
                ));
            }
            let names = self.conflict_side_names(layer, [document])?;
            let state = self.state()?;
            let mut sides = [0, 1].map(|side| {
                let side = &document["sides"][side];
                let term = side["termId"].as_str().unwrap_or_default();
                let step = side["provenance"]["stepId"].as_str().unwrap_or_default();
                let name = names.get(term).cloned();
                (
                    term,
                    name.unwrap_or_else(|| format!("Step {}", step.get(7..19).unwrap_or(step))),
                )
            });
            sides.sort_by_key(|side| side.1 != state.layer_label(layer));
            let sides = sides.each_ref().map(|(term, name)| (*term, &name[..]));
            let text = planned.marked_text(files, sides).map_err(merge_error)?;
            let text = String::from_utf8(text).map_err(merge_error)?;
            let path = &document["placements"][0]["path"];
            Ok(serde_json::json!({"conflictId":conflict,"path":path,"text":text}))
        })
    }

    /// Reads a Conflict that the Layer holds, once checked, and its files.
    fn with_conflict<T>(
        &self,
        layer: &LayerId,
        conflict: &ConflictId,
        read: impl FnOnce(&graph_merge::PlannedConflict, &graph_merge::Files) -> Result<T>,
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
        let files = graph_merge::Files::new(&objects.files, Some(&input.files), usize::MAX);
        conflict.validate_payload(&files).map_err(merge_error)?;
        read(conflict, &files)
    }
}

/// The path, the value and the file of the version that a term of a Conflict has.
fn version<'d>(
    document: &'d serde_json::Value,
    term: &ObjectId,
) -> Result<(&'d serde_json::Value, &'d serde_json::Value, Option<FileId>)> {
    let terms = ["bases", "sides"].iter();
    let mut terms = terms.flat_map(|kind| document[kind].as_array().into_iter().flatten());
    let version = terms.find(|version| version["termId"] == term.as_str());
    let version = version.ok_or(NativeClientError::Missing("term in conflict"))?;
    let count = |list: &serde_json::Value| list.as_array().map(Vec::len);
    let placements = &document["placements"];
    if (count(placements), count(&version["values"])) != (Some(1), Some(1)) {
        return Err(NativeClientError::InvalidState(
            "variant preview requires one canonical placement",
        ));
    }
    let value = &version["values"][0]["value"];
    let file = value["objectId"]
        .as_str()
        .filter(|_| value["kind"] == "file");
    let file = file.map(FileId::parse).transpose()?;
    Ok((&placements[0]["path"], value, file))
}
