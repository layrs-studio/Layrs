use super::*;

/// An explicit user edit after the Weave, never an automatically selected side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictReplacement {
    pub bytes: Vec<u8>,
    /// None for the bit that the versions tell.
    pub executable: Option<bool>,
}

/// Explicit choices per conflict; a conflict without one is retained.
/// The payloads stay the caller's: replacement bytes can be large.
#[derive(Debug, Clone, Copy)]
pub enum ConflictChoices<'a> {
    /// Exact canonical terms, applied to every anchor of the conflict at once.
    Terms(&'a BTreeMap<ConflictId, ObjectId>),
    Replacements(&'a BTreeMap<ConflictId, ConflictReplacement>),
    /// A subset of immutable text blocks. Partial output remains canonical
    /// Conflict data; the last block produces an ordinary File entry.
    Blocks(&'a BTreeMap<ConflictId, BTreeMap<ObjectId, ConflictBlockResolution>>),
}

impl ConflictChoices<'_> {
    /// The conflicts chosen for.
    fn len(&self) -> usize {
        match self {
            Self::Terms(terms) => terms.len(),
            Self::Replacements(replacements) => replacements.len(),
            Self::Blocks(blocks) => blocks.len(),
        }
    }

    /// The bytes the user wrote.
    fn written(&self) -> Vec<&[u8]> {
        match self {
            Self::Terms(_) => Vec::new(),
            Self::Replacements(replacements) => {
                replacements.values().map(|r| &r.bytes[..]).collect()
            }
            Self::Blocks(blocks) => {
                let choices = blocks.values().flat_map(BTreeMap::values);
                choices
                    .filter_map(|choice| match choice {
                        ConflictBlockResolution::Manual { bytes, .. } => Some(&bytes[..]),
                        _ => None,
                    })
                    .collect()
            }
        }
    }
}

/// Creates a descendant Step of an immutable conflicted Step. No input object
/// is changed.
pub fn resolve_conflicts(
    objects: &MergeObjects,
    source: Option<&dyn MergeFileSource>,
    parent: &StepId,
    choices: ConflictChoices<'_>,
    limits: GraphMergeLimits,
) -> MergeResult<InstallationBundle> {
    if choices.len() == 0 {
        return Err(GraphMergeError::NoChanges);
    }
    if choices.len() > limits.max_paths {
        return Err(GraphMergeError::Limit("resolution choices"));
    }
    if let ConflictChoices::Blocks(blocks) = choices {
        if blocks.values().map(BTreeMap::len).sum::<usize>() > limits.max_paths {
            return Err(GraphMergeError::Limit("block choices"));
        }
    }
    // Reject caller-supplied payloads before hashing/copying or serializing any
    // replacement content. Base64 expansion is reserved before allocation too.
    let mut replacement_bytes = 0usize;
    let mut replacement_wire = 0usize;
    for bytes in choices.written() {
        replacement_bytes = replacement_bytes
            .checked_add(bytes.len())
            .ok_or(GraphMergeError::Limit("replacement input bytes"))?;
        let encoded = bytes
            .len()
            .checked_add(2)
            .and_then(|n| n.checked_div(3))
            .and_then(|n| n.checked_mul(4))
            .ok_or(GraphMergeError::Limit("replacement output bytes"))?;
        replacement_wire = replacement_wire
            .checked_add(encoded)
            .ok_or(GraphMergeError::Limit("replacement output bytes"))?;
        if replacement_bytes > limits.max_input_bytes || replacement_wire > limits.max_output_bytes
        {
            return Err(GraphMergeError::Limit("replacement bytes"));
        }
    }
    let parent_step = objects.step(parent)?;
    let input = Files::new(&objects.files, source, limits.max_input_bytes);
    input.charge(replacement_bytes)?;
    InputValidator::new(objects, &input, limits).steps([parent])?;
    let mut resolution = Resolution {
        objects,
        input: &input,
        choices,
        proposed_conflicts: BTreeMap::new(),
        files: BTreeMap::new(),
        limits,
        applied: BTreeSet::new(),
        open: BTreeSet::new(),
        trees: BTreeMap::new(),
        bytes: replacement_wire,
    };
    let root = resolution.tree(parent_step.root_tree_id(), "", 0, false)?;
    let root = root.expect("a root, even empty");
    if resolution.applied.len() != choices.len() {
        return Err(invalid(
            "the Layer has no such conflict: it may be resolved already",
        ));
    }
    let step = Step::new(vec![parent.clone()], root).map_err(invalid)?;
    let mut conflicts = BTreeMap::new();
    resolution.conflicts(step.root_tree_id(), 0, &mut conflicts)?;
    // The proposed ones are counted.
    let mut kept = 0;
    for (id, conflict) in &conflicts {
        if !resolution.proposed_conflicts.contains_key(id) {
            kept += conflict.canonical_bytes()?.len();
        }
    }
    resolution.charge(kept, "output bytes")?;
    let files = resolution.files.iter().map(|(id, bytes)| (id, &bytes[..]));
    let (chunks, file_manifests) = captured(files)?;
    Ok(InstallationBundle {
        step,
        trees: resolution.trees.into_values().collect(),
        conflicts: conflicts.into_values().collect(),
        open: resolution.open,
        chunks,
        file_manifests,
    })
}

struct Resolution<'a> {
    objects: &'a MergeObjects,
    input: &'a Files<'a>,
    choices: ConflictChoices<'a>,
    proposed_conflicts: BTreeMap<ConflictId, PlannedConflict>,
    files: BTreeMap<FileId, std::borrow::Cow<'a, [u8]>>,
    limits: GraphMergeLimits,
    applied: BTreeSet<ConflictId>,
    open: BTreeSet<ConflictId>,
    /// The folders a choice changed.
    trees: BTreeMap<TreeId, Tree>,
    bytes: usize,
}
impl Resolution<'_> {
    /// The Tree `id` with the choices applied, itself if none is in it, or none
    /// for a folder in which they leave nothing. `in_term` when it is a version that
    /// was kept: the other paths of a Conflict of moved files are not in it. The
    /// validator bounded the entries it walks.
    fn tree(
        &mut self,
        id: &TreeId,
        prefix: &str,
        depth: usize,
        in_term: bool,
    ) -> MergeResult<Option<TreeId>> {
        if depth > self.limits.max_depth {
            return Err(GraphMergeError::Limit("depth"));
        }
        let tree = self
            .objects
            .trees
            .get(id)
            .ok_or_else(|| GraphMergeError::Missing(id.to_string()))?;
        let mut entries = vec![];
        for entry in tree.entries() {
            let mut entry = entry.clone();
            let path = joined(prefix, entry.name().as_str());
            let mut in_term = in_term;
            if let Some(id) = entry.target().conflict_id() {
                let conflict = self
                    .objects
                    .conflicts
                    .get(id)
                    .ok_or_else(|| GraphMergeError::Missing(id.to_string()))?;
                match self.chosen(conflict, id, &entry, &path)? {
                    Some(chosen) if chosen != entry => (entry, in_term) = (chosen, true),
                    Some(_) if in_term && conflict.is_multi_placement() => {
                        return Err(GraphMergeError::Unsupported(
                            "this version still has a conflict of moved files: keep another one"
                                .into(),
                        ));
                    }
                    Some(_) => {}
                    None => continue,
                }
            }
            if let Some(id) = entry.target().tree_id() {
                let Some(folder) = self.tree(id, &path, depth + 1, in_term)? else {
                    continue;
                };
                entry = TreeEntry::new(entry.name().clone(), TreeEntryTarget::tree(folder), false);
            }
            self.open.extend(entry.target().conflict_id().cloned());
            entries.push(entry);
        }
        if entries == tree.entries() {
            return Ok(Some(id.clone()));
        }
        if entries.is_empty() && !prefix.is_empty() {
            return Ok(None);
        }
        let tree = Tree::new(entries).map_err(invalid)?;
        let id = tree.id().clone();
        if !self.trees.contains_key(&id) {
            self.charge(tree.identity_len().map_err(invalid)?, "output bytes")?;
            self.trees.insert(id.clone(), tree);
        }
        Ok(Some(id))
    }
    /// What the choice for `conflict`, met at `path` as `entry`, puts there:
    /// `entry` itself without a choice, `None` for nothing.
    fn chosen(
        &mut self,
        conflict: &PlannedConflict,
        id: &ConflictId,
        entry: &TreeEntry,
        path: &str,
    ) -> MergeResult<Option<TreeEntry>> {
        let placed = |target, executable| TreeEntry::new(entry.name().clone(), target, executable);
        let one_file = || {
            if conflict.is_multi_placement() {
                return Err(GraphMergeError::Unsupported(
                    "a conflict of moved files takes one whole version, with `layrs resolve-term`"
                        .into(),
                ));
            }
            Ok(())
        };
        let chosen = match self.choices {
            ConflictChoices::Terms(terms) => {
                let Some(term) = terms.get(id) else {
                    return Ok(Some(entry.clone()));
                };
                conflict.selected_at(term, path)?
            }
            ConflictChoices::Replacements(replacements) => {
                let Some(replacement) = replacements.get(id) else {
                    return Ok(Some(entry.clone()));
                };
                one_file()?;
                let file = FileId::from_bytes(&replacement.bytes);
                let bytes = std::borrow::Cow::Borrowed(&replacement.bytes[..]);
                self.files.insert(file.clone(), bytes);
                let executable = replacement.executable;
                let executable = executable.or_else(|| conflict.executable()).ok_or_else(|| {
                    let rule = "the versions do not agree whether this file is executable: add `--executable` or `--not-executable`";
                    GraphMergeError::Unsupported(rule.into())
                })?;
                Some(placed(TreeEntryTarget::file(file), executable))
            }
            ConflictChoices::Blocks(blocks) => {
                let Some(choices) = blocks.get(id) else {
                    return Ok(Some(entry.clone()));
                };
                one_file()?;
                let room = self.limits.max_output_bytes.saturating_sub(self.bytes);
                let result = semantic_blocks::resolve_blocks(conflict, choices, self.input, room)?;
                for (id, bytes) in result.files {
                    self.charge(bytes.len(), "block output")?;
                    self.files.insert(id, std::borrow::Cow::Owned(bytes));
                }
                if let Some(conflict) = result.conflict {
                    let id = conflict.id();
                    self.charge(conflict.canonical_bytes()?.len(), "output bytes")?;
                    self.proposed_conflicts.insert(id.clone(), conflict);
                    Some(placed(TreeEntryTarget::conflict(id), false))
                } else if let Some((file, executable)) = result.file {
                    Some(placed(TreeEntryTarget::file(file), executable))
                } else {
                    Some(entry.clone())
                }
            }
        };
        self.applied.insert(id.clone());
        Ok(chosen)
    }

    fn charge(&mut self, bytes: usize, resource: &'static str) -> MergeResult<()> {
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > self.limits.max_output_bytes {
            return Err(GraphMergeError::Limit(resource));
        }
        Ok(())
    }

    fn conflicts(
        &self,
        id: &TreeId,
        depth: usize,
        output: &mut BTreeMap<ConflictId, PlannedConflict>,
    ) -> MergeResult<()> {
        if depth > self.limits.max_depth {
            return Err(GraphMergeError::Limit("depth"));
        }
        let tree = self
            .trees
            .get(id)
            .or_else(|| self.objects.trees.get(id))
            .ok_or_else(|| GraphMergeError::Missing(id.to_string()))?;
        for entry in tree.entries() {
            if let Some(id) = entry.target().tree_id() {
                self.conflicts(id, depth + 1, output)?;
            }
            if let Some(id) = entry.target().conflict_id() {
                let value = self
                    .proposed_conflicts
                    .get(id)
                    .or_else(|| self.objects.conflicts.get(id))
                    .ok_or_else(|| GraphMergeError::Missing(id.to_string()))?;
                if output.insert(id.clone(), value.clone()).is_none() {
                    for (_, retained) in value
                        .placed_entries("bases")?
                        .into_iter()
                        .chain(value.placed_entries("sides")?)
                    {
                        if let Some(tree) =
                            retained.as_ref().and_then(|entry| entry.target().tree_id())
                        {
                            self.conflicts(tree, depth + 1, output)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
