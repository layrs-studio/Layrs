//! The single-placement text subset of the normative Conflict schema: what
//! merged, and between that the blocks where the two sides conflict.
//! Every fragment is a File object, including empty fragments. Original terms
//! remain immutable and anchors are byte offsets in those original files.
use super::text::{MAX_PAYLOAD_BYTES, open_line};
use super::*;
use layrs_lens_text::{mark, marker_end};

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
    let id = file_id(value)?;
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
        let file = |term: &Value| -> MergeResult<Option<(String, FileId)>> {
            let value = &term["values"][0]["value"];
            let Some(executable) = value["executable"].as_bool() else {
                return Ok(None);
            };
            let id = file_value(value, executable)?;
            Ok(Some((text(&term["termId"])?.to_owned(), id)))
        };
        let base = match &array(conflict, "bases")?[..] {
            [base] => file(base)?,
            _ => None,
        };
        let sides = array(conflict, "sides")?.iter().map(file);
        let sides: Vec<_> = sides.collect::<MergeResult<_>>()?;
        let sides = sides.into_iter().collect::<Option<Vec<_>>>();
        let sides = sides.filter(|sides| sides.len() == 2);
        let (Some(sides), Some(executable)) = (sides, executable(conflict)) else {
            return Ok(None);
        };
        Ok(Some(Self {
            executable,
            base: base.as_ref().map(|base| base.0.clone()),
            files: base.into_iter().chain(sides).collect(),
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

/// The executable bit of what replaces the file of a Conflict: the merged one, over
/// that of the bases when they have the same. `None` when nothing tells it.
fn executable(conflict: &Value) -> Option<bool> {
    let bits = |role: &str| {
        let terms = conflict[role].as_array().into_iter().flatten();
        let bits = terms.map(|term| term["values"][0]["value"]["executable"].as_bool());
        bits.flatten().collect::<Vec<_>>()
    };
    let (bases, sides) = (bits("bases"), bits("sides"));
    let base = bases.first().copied();
    merged_bit(
        sides,
        base.filter(|bit| bases.iter().all(|base| base == bit)),
    )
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
        // Without the base where it is not all that the block replaces.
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
                file_id(segment)?;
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
                ids.insert(file_id(&fragment["value"])?);
            }
            if !block["resolution"].is_null() {
                ids.insert(file_id(&block["resolution"]["result"])?);
            }
        }
        for segment in array(&self.0, "segments")? {
            if segment["kind"] == "content" {
                ids.insert(file_id(segment)?);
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
            names.origins.insert(origin(term)?);
            for placed in array(term, "values")? {
                let value = &placed["value"];
                let object = || text(&value["objectId"]);
                match text(&value["kind"])? {
                    "absent" => {}
                    "file" => {
                        names.files.insert(file_id(value)?);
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
    /// each after those of the blocks before. The rest is the merged text. Returns how
    /// many bytes it compared: `files` verifies each file once.
    pub fn validate_payload(&self, files: &Files) -> MergeResult<u64> {
        let mut compared = 0;
        if array(&self.0, "blocks")?.is_empty() {
            return Ok(compared);
        }
        let blocks: BTreeMap<_, _> = array(&self.0, "blocks")?
            .iter()
            .map(|b| (b["blockId"].as_str().unwrap(), b))
            .collect();
        for (term, id) in Originals::of(&self.0)?.files {
            let original = files.text(&id)?;
            let mut at = 0;
            for segment in array(&self.0, "segments")? {
                let Some(id) = segment["blockId"].as_str() else {
                    continue;
                };
                let block = blocks[id];
                let Some(span) = of_term(&block["occurrenceAnchor"]["spans"], &term) else {
                    continue;
                };
                let value = of_term(&block["baseValues"], &term)
                    .or_else(|| of_term(&block["sideValues"], &term));
                let id = file_id(&value.expect("a value for each span")["value"])?;
                let position = |key: &str| span[key].as_u64().and_then(|at| at.try_into().ok());
                let lines = position("startByte").zip(position("endByte"));
                let (start, end): (usize, usize) = lines.ok_or_else(|| invalid("block anchor"))?;
                if start < at || original.get(start..end) != Some(&*files.text(&id)?) {
                    return Err(invalid("block anchor position/content"));
                }
                compared += (end - start) as u64;
                at = end;
            }
        }
        for id in self.payload_file_ids()? {
            files.text(&id)?;
        }
        Ok(compared)
    }

    /// The executable bit of a text written for it. `None` when its versions do not
    /// agree on it.
    pub(super) fn executable(&self) -> Option<bool> {
        let mut sides = self.0["sides"].as_array().into_iter().flatten();
        let is_file = |side: &Value| side["values"][0]["value"]["kind"] == "file";
        if sides.any(is_file) {
            executable(&self.0)
        } else {
            Some(false)
        }
    }

    /// Whether nothing of it is merged.
    pub(super) fn is_whole(&self) -> bool {
        self.0["blocks"] == json!([])
    }

    /// The Steps whose versions are in conflict.
    pub(super) fn sides(&self) -> MergeResult<Vec<StepId>> {
        array(&self.0, "sides")?.iter().map(origin).collect()
    }

    /// Its text and its executable bit, unless it has no blocks, there is no room for it or
    /// its versions do not agree on the bit: an open block is there as this `side` has it,
    /// or else as in a base.
    pub(super) fn file_with(
        &self,
        side: Option<&StepId>,
        files: &Files,
    ) -> MergeResult<Option<(Vec<u8>, bool)>> {
        let has_blocks = !array(&self.0, "blocks")?.is_empty();
        let Some(executable) = self.executable().filter(|_| has_blocks) else {
            return Ok(None);
        };
        let is_side =
            |term: &&Value| side.is_some_and(|side| term["provenance"]["stepId"] == side.as_str());
        let term = array(&self.0, "sides")?.iter().find(is_side);
        let term = term.and_then(|term| term["termId"].as_str());
        let open = |block: &Value, output: &mut Vec<u8>| {
            match term.and_then(|term| of_term(&block["sideValues"], term)) {
                Some(version) => {
                    output.extend_from_slice(&files.text(&file_id(&version["value"])?)?)
                }
                None => output.extend(open_line(text(&block["blockId"])?)),
            }
            Ok(())
        };
        match assembled(&self.0, files.room(), |id| files.text(id), open) {
            Err(GraphMergeError::Limit(_)) => Ok(None),
            text => Ok(Some((text?, executable))),
        }
    }

    /// The merged text of a Conflict by blocks whose payload is valid, with the
    /// versions of each open block between markers: those of these two terms, in this
    /// order, each with a name.
    pub fn marked_text(&self, files: &Files, sides: [(&str, &str); 2]) -> MergeResult<Vec<u8>> {
        let original = Originals::of(&self.0)?.files;
        let read = |(term, _): (&str, &str)| {
            files.text(
                original
                    .get(term)
                    .ok_or_else(|| invalid("block term set"))?,
            )
        };
        let end = marker_end([&read(sides[0])?, &read(sides[1])?]);
        let open = |block: &Value, text: &mut Vec<u8>| {
            let version = |(term, _)| {
                let version = of_term(&block["sideValues"], term);
                let version = version.ok_or_else(|| invalid("block term set"))?;
                files.text(&file_id(&version["value"])?)
            };
            let versions = [&*version(sides[0])?, &*version(sides[1])?];
            mark(text, versions, sides.map(|side| side.1), end);
            Ok(())
        };
        assembled(&self.0, MAX_PAYLOAD_BYTES, |id| files.text(id), open)
    }
}

fn origin(term: &Value) -> MergeResult<StepId> {
    StepId::parse(text(&term["provenance"]["stepId"])?).map_err(invalid)
}

/// The one of `values` that is of this term.
fn of_term<'v>(values: &'v Value, term: &str) -> Option<&'v Value> {
    let mut values = values.as_array()?.iter();
    values.find(|value| value["termId"] == term)
}

/// The File that a value or a segment names.
fn file_id(value: &Value) -> MergeResult<FileId> {
    FileId::parse(text(&value["objectId"])?).map_err(invalid)
}

/// The text of a Conflict by blocks, up to `limit` bytes, with what `open` adds for
/// each open block.
fn assembled<'a>(
    conflict: &Value,
    limit: usize,
    read: impl Fn(&FileId) -> MergeResult<FileBytes<'a>>,
    open: impl Fn(&Value, &mut Vec<u8>) -> MergeResult<()>,
) -> MergeResult<Vec<u8>> {
    let blocks = array(conflict, "blocks")?.iter();
    let blocks: BTreeMap<_, _> = blocks.map(|b| (b["blockId"].as_str(), b)).collect();
    let mut output = vec![];
    for segment in array(conflict, "segments")? {
        let block = segment["blockId"].as_str().map(|id| blocks[&Some(id)]);
        match block {
            Some(block) if block["resolution"].is_null() => open(block, &mut output)?,
            _ => {
                let settled = block.map_or(segment, |block| &block["resolution"]["result"]);
                output.extend_from_slice(&read(&file_id(settled)?)?);
            }
        }
        if output.len() > limit {
            return Err(GraphMergeError::Limit("resolved file"));
        }
    }
    Ok(output)
}
