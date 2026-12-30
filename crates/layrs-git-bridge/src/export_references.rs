//! Which native Steps an export publishes, and their Git names.
use super::*;

pub(super) struct Reference {
    pub(super) name: String,
    pub(super) step: StepId,
    /// The annotated tag it was imported as.
    pub(super) annotation: Option<String>,
}

/// The references of `mode` by name, and the reports of the imports they may
/// come from, by id.
pub(super) fn plan(
    reader: &dyn ScmReader,
    state: &WorkspaceState,
    mode: ExportMode,
    limits: GitBridgeLimits,
) -> Result<(Vec<Reference>, BTreeMap<String, ImportReport>)> {
    let mut plan = Plan {
        reader,
        state,
        limits,
        selected: None,
        references: vec![],
        imports: BTreeMap::new(),
    };
    match mode {
        ExportMode::Snapshot { step_id, reference } => plan.references.push(Reference {
            name: reference,
            step: step_id,
            annotation: None,
        }),
        ExportMode::History => plan.history()?,
        ExportMode::SelectedHistory { references } => {
            plan.selected = Some(references.into_iter().collect());
            plan.history()?;
        }
    }
    let Plan {
        selected,
        mut references,
        imports,
        ..
    } = plan;
    if selected.is_some_and(|mut names| {
        for reference in &references {
            names.remove(&reference.name);
        }
        !names.is_empty()
    }) {
        return Err(invalid(
            "selected export reference missing or ambiguous Layer base; choose exact exported head names",
        ));
    }
    if references.is_empty() {
        return Err(invalid("no native references to export"));
    }
    for reference in &references {
        valid_reference(&reference.name)?;
    }
    references.sort_by(|a, b| a.name.cmp(&b.name));
    refuse_collisions(&references)?;
    Ok((references, imports))
}

struct Plan<'a> {
    reader: &'a dyn ScmReader,
    state: &'a WorkspaceState,
    limits: GitBridgeLimits,
    /// The names to export; `None` for all.
    selected: Option<BTreeSet<String>>,
    references: Vec<Reference>,
    imports: BTreeMap<String, ImportReport>,
}
impl Plan<'_> {
    /// Every visible head and Marker, or the selected ones.
    fn history(&mut self) -> Result<()> {
        let view = &self.state.view;
        for layer in &self.state.layers {
            let base = git_name(layer.metadata(), "refs/heads", layer.name());
            let heads = view
                .layer_heads()
                .iter()
                .find(|h| h.layer_id() == layer.id())
                .ok_or_else(|| invalid("Layer heads missing"))?;
            // Load provenance before selection: an unselected imported
            // Layer can still own the commits of a selected native head.
            // A clone keeps the Layer, not its import Operation: such a
            // report is only required once a head is selected.
            self.load_import(layer.metadata(), false)?;
            for step in heads.step_ids() {
                let name = if heads.step_ids().len() == 1 {
                    base.clone()
                } else {
                    format!("{base}/head-{}", &step.as_str()[7..])
                };
                if self.takes(&name, layer.metadata())? {
                    self.references.push(Reference {
                        name,
                        step: step.clone(),
                        annotation: None,
                    });
                }
            }
        }
        for id in view.marker_ids() {
            let marker = self
                .reader
                .get_marker(id)
                .map_err(invalid)?
                .ok_or_else(|| invalid("Marker missing"))?;
            let name = git_name(marker.metadata(), "refs/tags", marker.name());
            self.load_import(marker.metadata(), false)?;
            if self.takes(&name, marker.metadata())? {
                let annotation = metadata_value(marker.metadata(), "git.importId")
                    .and_then(|id| self.imports.get(id))
                    .and_then(|report| report.references.iter().find(|r| r.git_ref == name))
                    .and_then(|r| r.annotated_tag_base64.clone());
                self.references.push(Reference {
                    name,
                    step: marker.target_step_id().clone(),
                    annotation,
                });
            }
        }
        Ok(())
    }

    /// Whether `name` is exported: the import it comes from must then be known.
    fn takes(&mut self, name: &str, metadata: &Metadata) -> Result<bool> {
        if self
            .selected
            .as_ref()
            .is_some_and(|names| !names.contains(name))
        {
            return Ok(false);
        }
        if self.references.len() >= self.limits.max_objects {
            let error = more_than(self.limits.max_objects, "references");
            return Err(error.or_select(Some("fewer of them (--ref)")));
        }
        self.load_import(metadata, true)?;
        Ok(true)
    }

    fn load_import(&mut self, metadata: &Metadata, required: bool) -> Result<()> {
        let Some(id) = metadata_value(metadata, "git.importId") else {
            return Ok(());
        };
        if self.imports.contains_key(id) {
            return Ok(());
        }
        let operation = install::import_operation_id(id, self.state.space.id())?;
        match self.reader.get_operation(&operation).map_err(invalid)? {
            Some(operation) => {
                let report = install::read_report(operation.metadata())?;
                self.imports.insert(id.to_owned(), report);
                Ok(())
            }
            None if required => Err(invalid("import provenance Operation missing")),
            // Its commits fall back to synthetic attribution.
            None => Ok(()),
        }
    }
}

/// The Git name an import kept, or the one of a native `name`.
fn git_name(metadata: &Metadata, namespace: &str, name: &str) -> String {
    metadata_value(metadata, "git.ref")
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{namespace}/layrs/{}", escape_ref(name)))
}

fn escape_ref(name: &str) -> String {
    name.as_bytes()
        .iter()
        .map(|b| {
            if b.is_ascii_alphanumeric() || [b'-', b'_'].contains(b) {
                (*b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// Refuses names, sorted, that Git cannot keep together.
fn refuse_collisions(references: &[Reference]) -> Result<()> {
    for pair in references.windows(2) {
        if pair[0].name == pair[1].name || pair[1].name.starts_with(&(pair[0].name.clone() + "/")) {
            return Err(invalid(
                "Git reference namespace collision; select an unambiguous snapshot",
            ));
        }
    }
    // Git's loose refs use filesystem paths. Windows cannot faithfully publish
    // case aliases or a file/directory alias; reject before creating the export.
    // Tree object names themselves remain canonical and may retain both cases.
    #[cfg(windows)]
    {
        let folded = references
            .iter()
            .map(|reference| reference.name.to_uppercase())
            .collect::<BTreeSet<_>>();
        if folded.len() != references.len()
            || folded.iter().any(|name| {
                name.match_indices('/')
                    .any(|(index, _)| folded.contains(&name[..index]))
            })
        {
            return Err(invalid(
                "Git reference case collision on Windows; select unambiguous refs",
            ));
        }
    }
    Ok(())
}
