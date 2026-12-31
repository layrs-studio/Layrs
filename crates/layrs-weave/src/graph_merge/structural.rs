use super::*;

impl PlannedConflict {
    /// Read single-placement structural conflicts and the exact three-term
    /// text-block subset, plus coupled exact-identity rename placements.
    /// Identity and exact JCS are checked here; call validate_payload after
    /// loading all referenced Files to validate semantic reconstruction, and
    /// [`RenameMerge::validate`] for the complete original Step/Tree closure.
    pub fn from_canonical_bytes(bytes: &[u8]) -> MergeResult<Self> {
        let value: Value = serde_json::from_slice(bytes).map_err(invalid)?;
        if canonical_json(&value).map_err(invalid)? != bytes {
            return Err(invalid("non-canonical Conflict JSON"));
        }
        if value["kind"] == "rename" && value["placements"].as_array().is_some_and(|p| p.len() > 1)
        {
            renames::check_shape(&value)?;
            return Ok(Self(value));
        }
        let p = value["placements"]
            .as_array()
            .filter(|p| p.len() == 1)
            .ok_or_else(|| {
                GraphMergeError::Unsupported("requires single-placement structural conflict".into())
            })?;
        let path = p[0]["path"]
            .as_str()
            .ok_or_else(|| invalid("conflict path"))?;
        let expected_placement = placement(path)?;
        if p[0] != expected_placement {
            return Err(invalid("conflict placement identity/shape"));
        }
        let name = RepoPathComponent::parse(path.rsplit('/').next().unwrap()).map_err(invalid)?;
        let parse_terms = |key: &str| -> MergeResult<Vec<TermEntry>> {
            let terms = value[key]
                .as_array()
                .ok_or_else(|| invalid("conflict term array"))?;
            if terms.len() > 64 || (key == "sides" && terms.len() < 2) {
                return Err(invalid("conflict term count"));
            }
            let mut parsed = vec![];
            let mut previous: Option<String> = None;
            for input in terms {
                let step = StepId::parse(
                    input["provenance"]["stepId"]
                        .as_str()
                        .ok_or_else(|| invalid("real Step provenance required"))?,
                )
                .map_err(invalid)?;
                let values = input["values"]
                    .as_array()
                    .filter(|v| v.len() == 1)
                    .ok_or_else(|| invalid("one placed value required"))?;
                let entry = value_entry(&values[0]["value"], &name)?;
                let expected = term(
                    if key == "sides" { "side" } else { "base" },
                    &step,
                    &entry,
                    &expected_placement,
                )?;
                if input != &expected {
                    return Err(invalid("conflict term identity/shape"));
                }
                let id = input["termId"].as_str().unwrap().to_string();
                if previous.as_ref().is_some_and(|p| p >= &id) {
                    return Err(invalid("term set must be sorted and unique"));
                }
                previous = Some(id);
                parsed.push((step, entry));
            }
            Ok(parsed)
        };
        let bases = parse_terms("bases")?;
        let sides = parse_terms("sides")?;
        let pin: Option<layrs_lens_sdk::LensPin> =
            serde_json::from_value(value["lensPin"].clone()).map_err(invalid)?;
        if let Some(pin) = &pin {
            pin.validate().map_err(invalid)?;
        }
        let implementation_digest = value["lensImplementationDigest"].as_str();
        if pin.is_some() != implementation_digest.is_some() {
            return Err(invalid(
                "Lens pin and implementation digest must both be present",
            ));
        }
        let mut expected = conflict(
            path,
            &bases,
            &sides,
            pin.as_ref().zip(implementation_digest),
        )?
        .0;
        let kind = value["kind"]
            .as_str()
            .ok_or_else(|| invalid("conflict kind"))?;
        if ![
            "content",
            "delete_modify",
            "rename",
            "type",
            "mode",
            "directory_file",
            "binary",
            "reference",
        ]
        .contains(&kind)
        {
            return Err(GraphMergeError::Unsupported("custom conflict kind".into()));
        }
        expected["kind"] = json!(kind);
        if value["blocks"].as_array().is_some_and(|b| !b.is_empty()) {
            semantic_blocks::validate_shape(&value, &mut expected)?;
        }
        expected.as_object_mut().unwrap().remove("conflictId");
        expected["conflictId"] = json!(digest("layrs-conflict-v1", &expected)?);
        if value != expected {
            return Err(invalid(
                "conflict identity, fields or unsupported rich resolution state",
            ));
        }
        Ok(Self(value))
    }

    /// What each term of `role` holds at `path`, one of its placements.
    fn entries_at(&self, role: &str, path: &str) -> MergeResult<Vec<TermEntry>> {
        let terms = self.0[role].as_array().expect("validated conflict terms");
        let terms = terms.iter().map(|term| {
            let step = StepId::parse(term["provenance"]["stepId"].as_str().unwrap());
            let id = ObjectId::parse(term["termId"].as_str().unwrap()).map_err(invalid)?;
            Ok((step.map_err(invalid)?, self.selected_at(&id, path)?))
        });
        terms.collect()
    }
}

pub(super) fn value_entry(
    value: &Value,
    name: &RepoPathComponent,
) -> MergeResult<Option<TreeEntry>> {
    let kind = value["kind"]
        .as_str()
        .ok_or_else(|| invalid("conflict value kind"))?;
    if kind == "absent" {
        if value != &json!({"kind":"absent"}) {
            return Err(invalid("absent value fields"));
        }
        return Ok(None);
    }
    let object = value["objectId"]
        .as_str()
        .ok_or_else(|| invalid("conflict value objectId"))?;
    let (target, executable) = match kind {
        "file" => (
            TreeEntryTarget::file(FileId::parse(object).map_err(invalid)?),
            value["executable"]
                .as_bool()
                .ok_or_else(|| invalid("file mode required"))?,
        ),
        "tree" => (
            TreeEntryTarget::tree(TreeId::parse(object).map_err(invalid)?),
            false,
        ),
        "symlink" => (
            TreeEntryTarget::symlink(SymlinkId::parse(object).map_err(invalid)?),
            false,
        ),
        _ => return Err(invalid("unsupported canonical conflict value")),
    };
    if kind != "file" && !value["executable"].is_null() {
        return Err(invalid("non-file mode must be null"));
    }
    Ok(Some(TreeEntry::new(name.clone(), target, executable)))
}

fn would_split() -> GraphMergeError {
    let rule = "a conflict of moved files is merged whole, and the other side changed a part of it";
    GraphMergeError::Unsupported(rule.into())
}

impl Planner<'_> {
    /// The text with markers of an entry that is a Conflict by blocks, as a file:
    /// what a base is for `git` when its own bases conflict.
    pub(super) fn marked(&self, entry: &TreeEntry) -> MergeResult<Option<TreeEntry>> {
        let conflict = entry.target().conflict_id();
        let conflict = conflict.and_then(|id| self.objects.conflicts.get(id));
        let Some(conflict) = conflict else {
            return Ok(None);
        };
        let text = conflict.text_as_base(self.files)?;
        let Some((text, executable)) = text.zip(conflict.executable()) else {
            return Ok(None);
        };
        let id = FileId::from_bytes(&text);
        let target = TreeEntryTarget::file(id.clone());
        let file = TreeEntry::new(entry.name().clone(), target, executable);
        Ok(self.files.keep(&id, &text).then_some(file))
    }

    /// The terms of a Conflict between `sides`, with those of the Conflicts among
    /// them instead of these: none is a value of another one.
    pub(super) fn expanded(
        &self,
        path: &str,
        bases: Vec<TermEntry>,
        sides: &[TermEntry],
    ) -> MergeResult<[Vec<TermEntry>; 2]> {
        let mut expanded = [vec![], vec![]];
        let sides = sides.iter().cloned().map(|side| (false, side));
        for (is_base, (step, entry)) in bases.into_iter().map(|b| (true, b)).chain(sides) {
            let [expanded_bases, expanded_sides] = &mut expanded;
            let own = if is_base {
                &mut *expanded_bases
            } else {
                expanded_sides
            };
            let Some(id) = entry.as_ref().and_then(|e| e.target().conflict_id()) else {
                own.push((step, entry));
                continue;
            };
            let stored = &self.objects.conflicts[id];
            self.require_vouched(stored)?;
            // The other paths of the Conflict would keep it.
            if !is_base && stored.is_multi_placement() {
                return Err(would_split());
            }
            if !is_base && stored.0["resolutionState"] == "partial" {
                return Err(GraphMergeError::Unsupported(
                    "resolve the other blocks of this conflict before merging it again".into(),
                ));
            }
            own.extend(stored.entries_at("sides", path)?);
            expanded_bases.extend(stored.entries_at("bases", path)?);
        }
        Ok(expanded)
    }

    /// Refuses a Conflict of the input that the result could not publish, or
    /// could not take apart to undo its Weave.
    fn require_vouched(&self, conflict: &PlannedConflict) -> MergeResult<()> {
        if self.receipt || !conflict.needs_receipt() {
            return Ok(());
        }
        Err(GraphMergeError::Unsupported(
            "a conflict on the way can only be recorded by its Weave: edit the files, or go back with `layrs undo`".into(),
        ))
    }

    /// Adds the Conflicts under a Tree of the result to the plan. `role` when a
    /// version of another Conflict holds this Tree: to keep a side or not would
    /// leave a Conflict of moved files on a part of its paths.
    pub(super) fn retain_conflicts(
        &mut self,
        id: &TreeId,
        depth: usize,
        role: Option<&'static str>,
    ) -> MergeResult<()> {
        if depth > self.plan.limits.max_depth {
            return Err(GraphMergeError::Limit("depth"));
        }
        if !self.retained_trees.insert((id.clone(), role)) {
            return Ok(());
        }
        let tree = self
            .plan
            .trees
            .get(id)
            .or_else(|| self.objects.trees.get(id))
            .ok_or_else(|| GraphMergeError::Missing(id.to_string()))?
            .clone();
        for entry in tree.entries() {
            if let Some(id) = entry.target().tree_id() {
                self.retain_conflicts(id, depth + 1, role)?;
            }
            if let Some(id) = entry.target().conflict_id() {
                if !self.plan.conflicts.contains_key(id) {
                    let conflict = self
                        .objects
                        .conflicts
                        .get(id)
                        .ok_or_else(|| GraphMergeError::Missing(id.to_string()))?
                        .clone();
                    self.require_vouched(&conflict)?;
                    self.charge(conflict.canonical_bytes()?.len())?;
                    self.plan.conflicts.insert(id.clone(), conflict.clone());
                }
                let conflict = self.plan.conflicts[id].clone();
                if role.is_none() {
                    self.plan.open.insert(id.clone());
                } else if role == Some("sides") && conflict.is_multi_placement() {
                    return Err(would_split());
                }
                for role in ["bases", "sides"] {
                    for (_, retained) in conflict.placed_entries(role)? {
                        if let Some(tree) = retained.as_ref().and_then(|e| e.target().tree_id()) {
                            self.retain_conflicts(tree, depth + 1, Some(role))?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
