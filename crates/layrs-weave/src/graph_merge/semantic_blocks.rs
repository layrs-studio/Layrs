//! The single-placement text subset of the normative Conflict schema: what
//! merged, and between that the blocks where the two sides conflict.
//! Every fragment is a File object, including empty fragments. Original terms
//! remain immutable and anchors are byte offsets in those original files.
use super::*;
use layrs_lens_text::mark;

mod build;
mod resolve;
pub(super) use build::{Version, in_blocks, lens_pieces};
pub use resolve::ConflictBlockResolution;
pub(super) use resolve::resolve_blocks;

/// The contents that a Conflict names.
type Fragments = BTreeMap<FileId, Vec<u8>>;

pub(super) fn reidentify(value: &mut Value) -> MergeResult<()> {
    value.as_object_mut().unwrap().remove("conflictId");
    value["conflictId"] = json!(digest("layrs-conflict-v1", value)?);
    Ok(())
}

fn block_id(conflict: &Value, block: &Value) -> MergeResult<String> {
    digest(
        "layrs-conflict-block-v1",
        &json!({
            "lensPin":conflict["lensPin"],
            "lensImplementationDigest":conflict["lensImplementationDigest"],
            "baseValues":block["baseValues"], "sideValues":block["sideValues"],
            "occurrenceAnchor":block["occurrenceAnchor"],
            "supportedMethods":block["supportedMethods"]
        }),
    )
    .map(|id| id.to_string())
}

fn array<'a>(value: &'a Value, key: &str) -> MergeResult<&'a Vec<Value>> {
    value[key]
        .as_array()
        .ok_or_else(|| invalid(format!("block {key} array")))
}

fn text(value: &Value) -> MergeResult<&str> {
    value
        .as_str()
        .ok_or_else(|| invalid("block string required"))
}

fn file_value(value: &Value, executable: bool) -> MergeResult<FileId> {
    let id = FileId::parse(text(&value["objectId"])?).map_err(invalid)?;
    if value != &json!({"kind":"file","objectId":id,"executable":executable}) {
        return Err(invalid("block requires exact file value and common mode"));
    }
    Ok(id)
}

/// The versions that the blocks of a Conflict are made of.
struct Originals {
    /// By term: both sides, and the base if it is alone and a file.
    files: BTreeMap<String, FileId>,
    base: Option<String>,
    /// The executable bit of the result.
    executable: bool,
}

impl Originals {
    /// `None` when the Conflict is not between two files, or does not tell which
    /// executable bit the result has.
    fn try_of(conflict: &Value) -> MergeResult<Option<Self>> {
        let file = |term: &Value| -> MergeResult<Option<(String, FileId, bool)>> {
            let value = &term["values"][0]["value"];
            let Some(executable) = value["executable"].as_bool() else {
                return Ok(None);
            };
            let id = file_value(value, executable)?;
            Ok(Some((text(&term["termId"])?.to_owned(), id, executable)))
        };
        let base = match &array(conflict, "bases")?[..] {
            [base] => file(base)?,
            _ => None,
        };
        let sides = array(conflict, "sides")?.iter().map(file);
        let sides: Vec<_> = sides.collect::<MergeResult<_>>()?;
        let sides = sides.into_iter().collect::<Option<Vec<_>>>();
        let sides = sides.filter(|sides| sides.len() == 2);
        let bits = sides.iter().flatten().map(|side| side.2);
        let executable = merged_bit(bits, base.as_ref().map(|base| base.2));
        let (Some(sides), Some(executable)) = (sides, executable) else {
            return Ok(None);
        };
        Ok(Some(Self {
            executable,
            base: base.as_ref().map(|base| base.0.clone()),
            files: (base.into_iter().chain(sides))
                .map(|(term, file, _)| (term, file))
                .collect(),
        }))
    }

    fn of(conflict: &Value) -> MergeResult<Self> {
        let content = conflict["kind"] == "content";
        let original = content.then(|| Self::try_of(conflict)).transpose()?;
        original.flatten().ok_or_else(|| {
            let reason = "blocks require two file sides with one executable bit";
            GraphMergeError::Unsupported(reason.into())
        })
    }
}

/// Validate exact shape and all intrinsic identities without loading file bytes.
/// Contextual reconstruction is performed separately after loading the closure.
pub(super) fn validate_shape(value: &Value, expected: &mut Value) -> MergeResult<()> {
    let original = Originals::of(value)?;
    let mode = original.executable;
    let sides = array(value, "sides")?.iter();
    let sides = sides.map(|term| text(&term["termId"]));
    let sides = sides.collect::<MergeResult<Vec<_>>>()?;
    let blocks = array(value, "blocks")?;
    let segments = array(value, "segments")?;
    if blocks.is_empty() || blocks.len() > 100_000 || segments.len() > 200_000 {
        return Err(GraphMergeError::Limit("canonical conflict blocks/segments"));
    }
    let mut ids = BTreeSet::new();
    let mut resolved = 0;
    let mut previous = None;
    for block in blocks {
        let id = block_id(value, block)?;
        if block["blockId"] != id || previous.as_ref().is_some_and(|p| p >= &id) {
            return Err(invalid("block identity/order"));
        }
        previous = Some(id.clone());
        ids.insert(id);
        let mut values = BTreeMap::new();
        // Without the base where another block replaces a part of it.
        let base = original.base.as_deref();
        let base = base.filter(|_| block["baseValues"] != json!([]));
        for (key, terms) in [("baseValues", base.as_slice()), ("sideValues", &sides[..])] {
            let fragments = array(block, key)?;
            if fragments.len() != terms.len() {
                return Err(invalid("block term set"));
            }
            for (fragment, term) in fragments.iter().zip(terms) {
                file_value(&fragment["value"], mode)?;
                if fragment != &json!({"termId":term,"value":fragment["value"]}) {
                    return Err(invalid("block term order/fields"));
                }
                values.insert((*term).to_owned(), fragment["value"].clone());
            }
        }
        let anchor = &block["occurrenceAnchor"];
        let spans = array(anchor, "spans")?;
        if spans.len() != values.len() {
            return Err(invalid("block span term set"));
        }
        for (span, term) in spans.iter().zip(values.keys()) {
            let start = span["startByte"]
                .as_u64()
                .ok_or_else(|| invalid("block start"))?;
            let end = span["endByte"]
                .as_u64()
                .ok_or_else(|| invalid("block end"))?;
            if start > end || span != &json!({"termId":term,"startByte":start,"endByte":end}) {
                return Err(invalid("block span shape/order"));
            }
        }
        if anchor
            != &json!({"kind":"text","placementId":value["placements"][0]["placementId"],"spans":spans})
        {
            return Err(invalid("block anchor shape"));
        }
        let resolution = &block["resolution"];
        if !resolution.is_null() {
            resolved += 1;
            let sources = array(resolution, "sourceTermIds")?;
            let names = sources.iter().map(text).collect::<MergeResult<Vec<_>>>()?;
            if names.is_empty()
                || names.windows(2).any(|w| w[0] >= w[1])
                || names.iter().any(|id| !original.files.contains_key(*id))
            {
                return Err(invalid("block resolution source set"));
            }
            file_value(&resolution["result"], mode)?;
            match text(&resolution["method"])? {
                "select_term"
                    if names.len() == 1 && values.get(names[0]) == Some(&resolution["result"]) => {}
                "manual" => {}
                _ => return Err(invalid("unsupported block resolution method/result")),
            }
            if resolution
                != &json!({"method":resolution["method"],"sourceTermIds":sources,"result":resolution["result"]})
            {
                return Err(invalid("block resolution fields"));
            }
        }
        if block
            != &json!({"blockId":block["blockId"],"baseValues":block["baseValues"],
            "sideValues":block["sideValues"],"supportedMethods":["manual","select_term"],
            "occurrenceAnchor":anchor,"resolution":resolution})
        {
            return Err(invalid("block fields/methods"));
        }
    }
    let mut used = BTreeSet::new();
    for segment in segments {
        match text(&segment["kind"])? {
            "content" => {
                FileId::parse(text(&segment["objectId"])?).map_err(invalid)?;
                if segment != &json!({"kind":"content","objectId":segment["objectId"]}) {
                    return Err(invalid("content segment fields"));
                }
            }
            "block" => {
                let id = text(&segment["blockId"])?;
                if !ids.contains(id)
                    || !used.insert(id.to_owned())
                    || segment != &json!({"kind":"block","blockId":id})
                {
                    return Err(invalid("block segment identity/multiplicity"));
                }
            }
            _ => return Err(invalid("unknown conflict segment")),
        }
    }
    if used != ids || resolved == blocks.len() {
        return Err(invalid("unused or fully resolved blocks"));
    }
    expected["blocks"] = json!(blocks);
    expected["segments"] = json!(segments);
    expected["resolutionState"] = json!(if resolved == 0 {
        "unresolved"
    } else {
        "partial"
    });
    Ok(())
}

impl PlannedConflict {
    /// The files that its blocks are checked, shown and resolved with: the
    /// versions they are made of, and what they name. None without blocks.
    pub fn payload_file_ids(&self) -> MergeResult<BTreeSet<FileId>> {
        let blocks = array(&self.0, "blocks")?;
        if blocks.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut ids: BTreeSet<_> = Originals::of(&self.0)?.files.into_values().collect();
        for block in blocks {
            for fragment in array(block, "baseValues")?
                .iter()
                .chain(array(block, "sideValues")?)
            {
                ids.insert(FileId::parse(text(&fragment["value"]["objectId"])?).map_err(invalid)?);
            }
            if !block["resolution"].is_null() {
                ids.insert(
                    FileId::parse(text(&block["resolution"]["result"]["objectId"])?)
                        .map_err(invalid)?,
                );
            }
        }
        for segment in array(&self.0, "segments")? {
            if segment["kind"] == "content" {
                ids.insert(FileId::parse(text(&segment["objectId"])?).map_err(invalid)?);
            }
        }
        Ok(ids)
    }

    /// What it names, in every term, placement and block.
    pub fn references(&self) -> MergeResult<ConflictReferences> {
        let mut names = ConflictReferences {
            files: self.payload_file_ids()?,
            ..ConflictReferences::default()
        };
        for term in array(&self.0, "bases")?
            .iter()
            .chain(array(&self.0, "sides")?)
        {
            let origin = text(&term["provenance"]["stepId"])?;
            names
                .origins
                .insert(StepId::parse(origin).map_err(invalid)?);
            for placed in array(term, "values")? {
                let value = &placed["value"];
                let object = || text(&value["objectId"]);
                match text(&value["kind"])? {
                    "absent" => {}
                    "file" => {
                        let file = FileId::parse(object()?).map_err(invalid)?;
                        names.files.insert(file);
                    }
                    "tree" => {
                        let tree = TreeId::parse(object()?).map_err(invalid)?;
                        names.trees.insert(tree);
                    }
                    "symlink" => {
                        let symlink = SymlinkId::parse(object()?).map_err(invalid)?;
                        names.symlinks.insert(symlink);
                    }
                    _ => return Err(invalid("unsupported canonical conflict value")),
                }
            }
        }
        Ok(names)
    }

    /// Checks that the versions in each block are what the originals have there,
    /// each after those of the blocks before. The rest is the merged text.
    pub fn validate_payload(
        &self,
        files: &BTreeMap<FileId, Vec<u8>>,
        source: Option<&dyn MergeFileSource>,
    ) -> MergeResult<()> {
        self.validate_payload_in(&Files::new(files, source, usize::MAX))
    }

    /// [`PlannedConflict::validate_payload`] over resident and lazily loaded
    /// content. Every File read is verified against its FileId.
    pub(in crate::graph_merge) fn validate_payload_in(&self, files: &Files) -> MergeResult<()> {
        if array(&self.0, "blocks")?.is_empty() {
            return Ok(());
        }
        let blocks: BTreeMap<_, _> = array(&self.0, "blocks")?
            .iter()
            .map(|b| (b["blockId"].as_str().unwrap(), b))
            .collect();
        for (term, id) in Originals::of(&self.0)?.files {
            let original = file_bytes(files, &id)?;
            let mut at = 0;
            for segment in array(&self.0, "segments")? {
                let Some(id) = segment["blockId"].as_str() else {
                    continue;
                };
                let block = blocks[id];
                let of_term = |values: &'_ Value| {
                    let mut values = values.as_array().unwrap().iter();
                    values.find(|value| value["termId"] == term).cloned()
                };
                let Some(span) = of_term(&block["occurrenceAnchor"]["spans"]) else {
                    continue;
                };
                let value = of_term(&block["baseValues"]).or_else(|| of_term(&block["sideValues"]));
                let id = &value.expect("a value for each span")["value"]["objectId"];
                let id = FileId::parse(text(id)?).map_err(invalid)?;
                let position = |key: &str| span[key].as_u64().and_then(|at| at.try_into().ok());
                let lines = position("startByte").zip(position("endByte"));
                let (start, end): (usize, usize) = lines.ok_or_else(|| invalid("block anchor"))?;
                if start < at || original.get(start..end) != Some(&*file_bytes(files, &id)?) {
                    return Err(invalid("block anchor position/content"));
                }
                at = end;
            }
        }
        for id in self.payload_file_ids()? {
            file_bytes(files, &id)?;
        }
        Ok(())
    }

    /// The executable bit of a text written for it: the merged one, or that of any
    /// side when nothing tells it.
    pub(super) fn executable(&self) -> bool {
        let bits = |role: &str| {
            let terms = self.0[role].as_array().into_iter().flatten();
            let bits = terms.map(|term| term["values"][0]["value"]["executable"].as_bool());
            bits.collect::<Vec<_>>()
        };
        let base = match bits("bases")[..] {
            [base] => base,
            _ => None,
        };
        let sides = || bits("sides").into_iter().flatten();
        merged_bit(sides(), base).unwrap_or_else(|| sides().any(|side| side))
    }

    /// Its text with markers, unless it has no blocks.
    pub(super) fn text_as_base(&self, files: &Files) -> MergeResult<Option<Vec<u8>>> {
        if array(&self.0, "blocks")?.is_empty() {
            return Ok(None);
        }
        let read = |id: &FileId| file_bytes(files, id);
        assembled(&self.0, &BTreeMap::new(), usize::MAX, read).map(Some)
    }

    /// The merged text of a Conflict by blocks whose payload is valid, up to
    /// `limit` bytes, with the versions of each open block between markers: with
    /// `names` for their terms, or the terms.
    pub fn marked_text(
        &self,
        files: &BTreeMap<FileId, Vec<u8>>,
        source: Option<&dyn MergeFileSource>,
        names: &BTreeMap<String, String>,
        limit: usize,
    ) -> MergeResult<Vec<u8>> {
        let files = Files::new(files, source, usize::MAX);
        assembled(&self.0, names, limit, |id| file_bytes(&files, id))
    }
}

/// The text of a Conflict by blocks, up to `limit` bytes, with the versions of
/// each open block between markers.
fn assembled<'a>(
    conflict: &Value,
    names: &BTreeMap<String, String>,
    limit: usize,
    read: impl Fn(&FileId) -> MergeResult<FileBytes<'a>>,
) -> MergeResult<Vec<u8>> {
    let bytes = |file: &Value| read(&FileId::parse(text(&file["objectId"])?).map_err(invalid)?);
    let original = Originals::of(conflict)?;
    let blocks = array(conflict, "blocks")?.iter();
    let blocks: BTreeMap<_, _> = blocks.map(|b| (b["blockId"].as_str(), b)).collect();
    let mut output = vec![];
    for segment in array(conflict, "segments")? {
        let block = segment["blockId"].as_str().map(|id| blocks[&Some(id)]);
        match block {
            Some(block) if block["resolution"].is_null() => {
                let versions = array(block, "sideValues")?.iter();
                let versions = versions.map(|side| {
                    let term = text(&side["termId"])?;
                    let mut spans = array(&block["occurrenceAnchor"], "spans")?.iter();
                    let span = spans.find(|span| span["termId"] == term);
                    let at = |key| span.and_then(|span| usize::try_from(span[key].as_u64()?).ok());
                    let lines = at("startByte").zip(at("endByte"));
                    let lines = lines.ok_or_else(|| invalid("block anchor"))?;
                    let name = names.get(term).map_or(term, |name| name);
                    Ok((read(&original.files[term])?, lines.0..lines.1, name))
                });
                let versions = versions.collect::<MergeResult<Vec<_>>>()?;
                let [(one, one_lines, one_name), (other, other_lines, other_name)] = &versions[..]
                else {
                    return Err(invalid("block term set"));
                };
                let lines = [one_lines.clone(), other_lines.clone()];
                let names = [*one_name, *other_name];
                mark(&mut output, [one, other], &lines, names);
            }
            Some(block) => output.extend_from_slice(&bytes(&block["resolution"]["result"])?),
            None => output.extend_from_slice(&bytes(segment)?),
        }
        if output.len() > limit {
            return Err(GraphMergeError::Limit("resolved file"));
        }
    }
    Ok(output)
}

/// `Files::get` verifies the FileId of every resident or loaded value.
fn file_bytes<'a>(files: &Files<'a>, id: &FileId) -> MergeResult<FileBytes<'a>> {
    let bytes = files.get(id, "block file hash/text")?;
    if std::str::from_utf8(&bytes).is_err() || bytes.contains(&0) {
        return Err(invalid("block file hash/text"));
    }
    Ok(bytes)
}
