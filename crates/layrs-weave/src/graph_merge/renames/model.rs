use super::*;

/// A normative multi-placement proposal derived from exact original Trees.
/// PlannedConflict accepts its canonical shape; readers must additionally
/// validate its [`RenameMerge`] before planning or resolving it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedRenameConflict(Value);

impl PlannedRenameConflict {
    pub(super) fn from_shape(value: Value) -> Self {
        Self(value)
    }
    pub fn id(&self) -> ConflictId {
        ConflictId::parse(self.0["conflictId"].as_str().unwrap()).expect("derived Conflict ID")
    }
    pub fn document(&self) -> &Value {
        &self.0
    }
    pub fn canonical_bytes(&self) -> MergeResult<Vec<u8>> {
        canonical_json(&self.0).map_err(invalid)
    }
}

/// The merge of two Steps that renames made conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameMerge {
    bases: Vec<StepId>,
    sides: Vec<StepId>,
    conflicts: BTreeSet<ConflictId>,
}

impl RenameMerge {
    /// The merges that the Conflicts of renames among `conflicts` name.
    pub fn of<'a>(conflicts: impl IntoIterator<Item = &'a PlannedConflict>) -> Vec<Self> {
        let mut merges = BTreeMap::<_, BTreeSet<_>>::new();
        for conflict in conflicts.into_iter().filter(|c| c.is_multi_placement()) {
            let steps = ["bases", "sides"].map(|role| {
                let terms = conflict.0[role].as_array().unwrap().iter();
                let ids = terms.map(|term: &Value| term["provenance"]["stepId"].as_str().unwrap());
                let steps: BTreeSet<_> = ids.map(|id| StepId::parse(id).unwrap()).collect();
                Vec::from_iter(steps)
            });
            merges.entry(steps).or_default().insert(conflict.id());
        }
        let mut found = Vec::with_capacity(merges.len());
        for ([bases, sides], conflicts) in merges {
            found.push(Self {
                bases,
                sides,
                conflicts,
            });
        }
        found
    }

    pub fn bases(&self) -> &[StepId] {
        &self.bases
    }

    pub fn sides(&self) -> &[StepId] {
        &self.sides
    }

    /// Finds the Conflicts again in the Steps they name: only their complete
    /// Trees, and the ancestry of the sides, prove a placement.
    pub fn validate(&self, objects: &MergeObjects, limits: GraphMergeLimits) -> MergeResult<()> {
        let bases = Ancestry::read(&self.sides, |id| objects.parents(id))?
            .merge_bases(|id| objects.parents(id))?;
        if bases != self.bases {
            return Err(invalid("rename base does not match original side ancestry"));
        }
        let found = conflicts(objects, &bases[0], &self.sides, limits)?;
        let found: BTreeSet<_> = found.iter().map(PlannedRenameConflict::id).collect();
        if !self.conflicts.is_subset(&found) {
            return Err(invalid("rename proposal differs from actual source Trees"));
        }
        Ok(())
    }
}

pub(super) fn conflict(
    base: &Snapshot,
    sides: &[Snapshot],
    paths: &BTreeSet<&RepoPath>,
    movements: &Movements,
) -> MergeResult<PlannedRenameConflict> {
    let mut placements = vec![];
    for &path in paths {
        let source = movements.sources.contains(path);
        let role = match (source, movements.destinations.contains(path)) {
            (true, false) => "source",
            (false, true) => "destination",
            _ => "affected",
        };
        let mut value = json!({"path":path,"role":role});
        value["placementId"] = json!(digest("layrs-conflict-placement-v1", &value)?);
        placements.push(value);
    }
    placements.sort_by(|a, b| a["placementId"].as_str().cmp(&b["placementId"].as_str()));
    let make_term = |kind: &str, Snapshot { step, entries }: &Snapshot| -> MergeResult<Value> {
        let mut values = vec![];
        for placement in &placements {
            let path = RepoPath::parse(placement["path"].as_str().unwrap()).map_err(invalid)?;
            let entry = entries.get(&path).cloned();
            // The common term encoder supplies the sole normative value shape.
            let single = term(kind, step, &entry, placement)?;
            values.push(single["values"][0].clone());
        }
        let mut value =
            json!({"termKind":kind,"provenance":{"kind":"step","stepId":step},"values":values});
        value["termId"] = json!(digest("layrs-conflict-term-v1", &value)?);
        Ok(value)
    };
    let bases = vec![make_term("base", base)?];
    let mut side_terms = sides
        .iter()
        .map(|side| make_term("side", side))
        .collect::<MergeResult<Vec<_>>>()?;
    side_terms.sort_by(|a, b| a["termId"].as_str().cmp(&b["termId"].as_str()));
    let origins: BTreeSet<_> = std::iter::once(base)
        .chain(sides)
        .map(|snapshot| &snapshot.step)
        .collect();
    let mut value = json!({"schemaVersion":"layrs.scm.conflict.v1","kind":"rename","placements":placements,
        "bases":bases,"sides":side_terms,"lensPin":null,"lensImplementationDigest":null,"renderedObjectId":null,
        "resolutionState":"unresolved","placementResolutions":[],"blocks":[],"segments":[],"originStepIds":origins});
    value["conflictId"] = json!(digest("layrs-conflict-v1", &value)?);
    Ok(PlannedRenameConflict(value))
}
