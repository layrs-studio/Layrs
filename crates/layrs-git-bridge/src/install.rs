use super::*;
use crate::Result;
use layrs_client_core::native_scm::{MutationStamp, NativeWorkspace};
use layrs_store::scm::*;
use layrs_store_local::scm_v1::NativeScmReader;
use std::collections::BTreeSet;

#[path = "install_replay.rs"]
mod replay;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportOutcome {
    pub import_id: String,
    pub already_imported: bool,
    pub operation_id: OperationId,
    pub layer_ids: Vec<LayerId>,
    pub marker_ids: Vec<MarkerId>,
}
pub(crate) fn import_operation_id(id: &str, space: &SpaceId) -> Result<OperationId> {
    OperationId::parse(format!(
        "operation:git-import-{}",
        named_id(space.as_str(), id)
    ))
    .map_err(invalid)
}
fn named_id(import: &str, name: &str) -> String {
    blake3::hash(format!("{import}\0{name}").as_bytes())
        .to_hex()
        .to_string()
}
fn layer_id(scope: &str, reference: &GitRefMapping) -> Result<LayerId> {
    LayerId::parse(format!("layer:git-{}", named_id(scope, &reference.git_ref))).map_err(invalid)
}
fn marker_id(scope: &str, reference: &GitRefMapping) -> Result<MarkerId> {
    MarkerId::parse(format!(
        "marker:git-{}",
        named_id(scope, &reference.git_ref)
    ))
    .map_err(invalid)
}
fn observation_id(scope: &str, commit: &GitCommitMapping) -> Result<ObservationId> {
    ObservationId::parse(format!(
        "observation:git-{}",
        named_id(scope, &commit.git_id)
    ))
    .map_err(invalid)
}
/// The name of the Layer or Marker a reference becomes.
fn native_name(reference: &GitRefMapping) -> Result<String> {
    let name = reference.git_ref.as_str();
    name.strip_prefix("refs/heads/")
        .or_else(|| name.strip_prefix("refs/tags/"))
        .map(|name| format!("git/{name}"))
        .ok_or_else(|| invalid("unsupported import reference"))
}
/// Where a Layer or a Marker comes from.
fn reference_origin<'a>(
    import_id: &'a str,
    reference: &'a GitRefMapping,
) -> [(&'static str, &'a str); 3] {
    [
        ("git.importId", import_id),
        ("git.ref", &reference.git_ref),
        ("git.commitId", &reference.git_id),
    ]
}
/// Where the observation of a Step comes from.
fn commit_origin<'a>(
    import_id: &'a str,
    commit: &'a GitCommitMapping,
) -> [(&'static str, &'a str); 2] {
    [
        ("git.commitId", &commit.git_id),
        ("git.importId", import_id),
    ]
}
fn metadata_of(origin: &[(&str, &str)]) -> Result<Metadata> {
    let entries = origin
        .iter()
        .map(|(key, value)| MetadataEntry::new(*key, *value))
        .collect::<std::result::Result<_, _>>()
        .map_err(invalid)?;
    Metadata::new(entries).map_err(invalid)
}
pub(crate) fn report_metadata(report: &ImportReport) -> Result<Metadata> {
    let text = serde_json::to_string(report).map_err(invalid)?;
    let mut entries = vec![MetadataEntry::new("git.importId", &report.import_id).map_err(invalid)?];
    let chars = text.chars().collect::<Vec<_>>();
    for (index, chunk) in chars.chunks(12000).enumerate() {
        entries.push(
            MetadataEntry::new(
                format!("git.report.{index:06}"),
                chunk.iter().collect::<String>(),
            )
            .map_err(invalid)?,
        );
    }
    Metadata::new(entries).map_err(invalid)
}
pub(crate) fn read_report(metadata: &Metadata) -> Result<ImportReport> {
    let text = metadata
        .entries()
        .iter()
        .filter(|entry| entry.key().starts_with("git.report."))
        .map(MetadataEntry::value)
        .collect::<String>();
    let report: ImportReport = serde_json::from_str(&text).map_err(invalid)?;
    if metadata_value(metadata, "git.importId") != Some(report.import_id.as_str()) {
        return Err(invalid("Git provenance import ID mismatch"));
    }
    let mut projection = report.clone();
    projection.import_id.clear();
    if blake3::hash(&canonical_json(&projection).map_err(invalid)?)
        .to_hex()
        .as_str()
        != report.import_id
    {
        return Err(invalid("Git provenance report digest mismatch"));
    }
    Ok(report)
}
impl ImportPlan {
    /// Installs one complete import atomically. The source is never changed;
    /// checkout state remains at its current snapshot. Stable import identity
    /// makes retries/restarts return AlreadyImported without duplicate refs.
    pub fn install(&self, workspace: &NativeWorkspace) -> Result<ImportOutcome> {
        self.install_expected(workspace, &ExpectedBridgeState::capture(workspace)?)
    }

    /// Uses the reviewed state to prepare every CAS expectation, never a fresh base.
    pub fn install_expected(
        &self,
        workspace: &NativeWorkspace,
        expected: &ExpectedBridgeState,
    ) -> Result<ImportOutcome> {
        self.install_expected_with(workspace, expected, |batch, contents| {
            expected.apply_batch(workspace, batch, contents, |id| self.contents.read(id))
        })
    }

    // A single writer boundary also lets fault recipes exercise the exact
    // production batch, including its immutable transaction receipt.
    #[cfg(test)]
    pub(crate) fn install_with(
        &self,
        workspace: &NativeWorkspace,
        apply: impl FnOnce(&WriteBatch, &[(ChunkId, u64)]) -> Result<ApplyBatchOutcome>,
    ) -> Result<ImportOutcome> {
        self.install_expected_with(workspace, &ExpectedBridgeState::capture(workspace)?, apply)
    }

    pub(crate) fn install_expected_with(
        &self,
        workspace: &NativeWorkspace,
        expected: &ExpectedBridgeState,
        apply: impl FnOnce(&WriteBatch, &[(ChunkId, u64)]) -> Result<ApplyBatchOutcome>,
    ) -> Result<ImportOutcome> {
        expected.validate(workspace)?;
        let state = expected.state();
        let space = state.space.id();
        let scope = format!("{space}:{}", self.report.import_id);
        let mut outcome = self.outcome(space, &scope)?;
        let store = workspace.open_store().map_err(invalid)?;
        let reader = NativeScmReader::new(&store).map_err(invalid)?;
        let existing = reader.get_operation(&outcome.operation_id);
        if let Some(existing) = existing.map_err(invalid)? {
            replay::validate(&reader, &existing, space, &scope, &self.report)?;
            outcome.already_imported = true;
            return Ok(outcome);
        }
        let known = NativeScmReader::new(&store)
            .map_err(invalid)?
            .with_positive_evidence();
        let contents = self.contents.descriptors().into_iter();
        let contents = not_admitted(&known, space, contents, |(id, _)| {
            StoreObjectId::ChunkRaw(id.clone())
        })?;
        let objects = self.objects.iter();
        let objects = not_admitted(&known, space, objects, |object| object.object_id())?;
        let batch = NativeImport {
            report: &self.report,
            expected,
            reader: &reader,
            scope: &scope,
            stamp: MutationStamp::fresh().map_err(invalid)?,
        }
        .batch(&outcome.operation_id, objects, &contents)?;
        drop((reader, known));
        drop(store);
        apply(&batch, &contents)?;
        Ok(outcome)
    }

    /// The ids this import has in `space`, whether it is there yet or not.
    fn outcome(&self, space: &SpaceId, scope: &str) -> Result<ImportOutcome> {
        let mut outcome = ImportOutcome {
            import_id: self.report.import_id.clone(),
            already_imported: false,
            operation_id: import_operation_id(&self.report.import_id, space)?,
            layer_ids: vec![],
            marker_ids: vec![],
        };
        for reference in &self.report.references {
            if reference.git_ref.starts_with("refs/heads/") {
                outcome.layer_ids.push(layer_id(scope, reference)?);
            } else {
                outcome.marker_ids.push(marker_id(scope, reference)?);
            }
        }
        Ok(outcome)
    }
}

/// The `items` whose object `space` has not admitted. As for a capture, an
/// admitted object is durable, verified and closed in this Space already.
fn not_admitted<T>(
    known: &NativeScmReader<'_>,
    space: &SpaceId,
    items: impl Iterator<Item = T>,
    object_id: impl Fn(&T) -> StoreObjectId,
) -> Result<Vec<T>> {
    let mut missing = vec![];
    for item in items {
        let admitted = known.object_admitted_metadata(&object_id(&item), space);
        if !admitted.map_err(invalid)? {
            missing.push(item);
        }
    }
    Ok(missing)
}

/// What an import adds to the reviewed native state.
struct NativeImport<'a> {
    report: &'a ImportReport,
    expected: &'a ExpectedBridgeState,
    reader: &'a NativeScmReader<'a>,
    scope: &'a str,
    stamp: MutationStamp,
}
impl NativeImport<'_> {
    fn space(&self) -> &SpaceId {
        self.expected.state.space.id()
    }

    /// The batch of this import, with the `objects` and `contents` its Space
    /// lacks.
    fn batch(
        &self,
        operation_id: &OperationId,
        objects: Vec<&CanonicalObject>,
        contents: &[(ChunkId, u64)],
    ) -> Result<WriteBatch> {
        let (view, mut records) = self.view()?;
        let operation = Operation::new(
            operation_id.clone(),
            self.space().clone(),
            vec![self.expected.state.operation.id().clone()],
            view.id().clone(),
            OperationKind::ReceiveRemoteState,
            "Import Git history",
            vec![],
            None,
            None,
            self.stamp.timestamp.clone(),
            report_metadata(self.report)?,
        )
        .map_err(invalid)?;
        records.push(EntityRecord::Operation(operation));
        for commit in &self.report.commits {
            let observation = self.observation(operation_id, commit)?;
            records.push(EntityRecord::StepObservation(observation));
        }
        let mutations = self.mutations(&view, operation_id)?;
        let view = CanonicalObject::RepositoryView(view);
        let objects: Vec<_> = std::iter::once(view)
            .chain(objects.into_iter().cloned())
            .collect();
        let contents = contents.iter();
        let admissions = objects
            .iter()
            .map(CanonicalObject::object_id)
            .chain(contents.map(|(id, _)| StoreObjectId::ChunkRaw(id.clone())))
            .map(|id| SpaceObjectAdmission::new(self.space().clone(), id))
            .collect();
        let id = named_id(self.space().as_str(), &self.report.import_id);
        let id = TransactionId::new(format!("transaction:git-import-{id}")).map_err(invalid)?;
        WriteBatch::new(id, objects, records, admissions, mutations).map_err(invalid)
    }

    /// The reviewed View with a Layer or a Marker for each reference, and the
    /// records of these.
    fn view(&self) -> Result<(RepositoryView, Vec<EntityRecord>)> {
        self.require_free_names()?;
        let view = &self.expected.state.view;
        let mut layer_heads = view.layer_heads().to_vec();
        let mut marker_ids = view.marker_ids().to_vec();
        let mut records = vec![];
        for reference in &self.report.references {
            if reference.git_ref.starts_with("refs/heads/") {
                let layer = self.layer(reference)?;
                let heads = vec![reference.step_id.clone()];
                layer_heads.push(LayerHeadSet::new(layer.id().clone(), heads).map_err(invalid)?);
                records.push(EntityRecord::Layer(layer));
            } else {
                let marker = self.marker(reference)?;
                marker_ids.push(marker.id().clone());
                records.push(EntityRecord::Marker(marker));
            }
        }
        let view = RepositoryView::new(
            self.space().clone(),
            layer_heads,
            marker_ids,
            view.release_ids().to_vec(),
            view.worktrees().to_vec(),
        )
        .map_err(invalid)?;
        Ok((view, records))
    }

    /// Refuses a reference whose native name is taken.
    fn require_free_names(&self) -> Result<()> {
        let state = &self.expected.state;
        let layers: BTreeSet<_> = state.layers.iter().map(|l| l.name().to_owned()).collect();
        let mut markers = BTreeSet::new();
        for id in state.view.marker_ids() {
            let marker = self.reader.get_marker(id).map_err(invalid)?;
            markers.extend(marker.map(|marker| marker.name().to_owned()));
        }
        for reference in &self.report.references {
            let name = native_name(reference)?;
            let (kind, taken) = match reference.git_ref.starts_with("refs/heads/") {
                true => ("Layer", &layers),
                false => ("Marker", &markers),
            };
            if taken.contains(&name) {
                return Err(invalid(format!("native {kind} name collision: {name}")));
            }
        }
        Ok(())
    }

    fn layer(&self, reference: &GitRefMapping) -> Result<Layer> {
        Layer::new(
            layer_id(self.scope, reference)?,
            self.space().clone(),
            native_name(reference)?,
            LayerKind::Exploration,
            LayerStatus::Active,
            vec![],
            LayerSettings::new(true, 500).map_err(invalid)?,
            self.stamp.timestamp.clone(),
            metadata_of(&reference_origin(&self.report.import_id, reference))?,
        )
        .map_err(invalid)
    }

    fn marker(&self, reference: &GitRefMapping) -> Result<Marker> {
        let name = native_name(reference)?;
        Marker::new(
            marker_id(self.scope, reference)?,
            self.space().clone(),
            reference.step_id.clone(),
            MarkerKind::Checkpoint,
            &name,
            &name,
            "Imported Git tag; exact annotation retained in import provenance",
            None,
            self.stamp.timestamp.clone(),
            vec![],
            metadata_of(&reference_origin(&self.report.import_id, reference))?,
        )
        .map_err(invalid)
    }

    fn observation(
        &self,
        operation_id: &OperationId,
        commit: &GitCommitMapping,
    ) -> Result<StepObservation> {
        Ok(StepObservation::new(
            observation_id(self.scope, commit)?,
            commit.step_id.clone(),
            Some(self.space().clone()),
            Some(operation_id.clone()),
            None,
            None,
            None,
            self.stamp.timestamp.clone(),
            CaptureReason::Received,
            metadata_of(&commit_origin(&self.report.import_id, commit))?,
        ))
    }

    /// Moves the reviewed heads to the import and its `view`.
    fn mutations(
        &self,
        view: &RepositoryView,
        operation_id: &OperationId,
    ) -> Result<Vec<StoreMutation>> {
        let state = &self.expected.state;
        let heads = &self.expected.operation_heads;
        // The shared CAS frontier may contain several independent Worktrees.
        // This import has only its own current Operation as a parent.
        let mut next_heads: BTreeSet<_> = heads
            .iter()
            .filter(|id| *id != state.operation.id())
            .cloned()
            .collect();
        next_heads.insert(operation_id.clone());
        let current = &self.expected.repository_view;
        let view = RepositoryViewCas::new(
            self.space().clone(),
            current.generation(),
            current.view_id().cloned(),
            view.id().clone(),
        );
        let heads = OperationHeadsCas::new(
            self.space().clone(),
            heads.clone(),
            operation_id.clone(),
            next_heads.into_iter().collect(),
        );
        let active = WorktreeActiveOperationCas::new(
            state.worktree.id().clone(),
            state.operation.id().clone(),
            operation_id.clone(),
        );
        Ok(vec![
            StoreMutation::RepositoryView(view.map_err(invalid)?),
            StoreMutation::OperationHeads(heads.map_err(invalid)?),
            StoreMutation::WorktreeActiveOperation(active.map_err(invalid)?),
        ])
    }
}
