use super::*;

/// Verify immutable import provenance against its historical View. Current
/// heads may have advanced since the import and must never be reset on retry.
pub(super) fn validate(
    reader: &impl ScmReader,
    operation: &Operation,
    space: &SpaceId,
    scope: &str,
    report: &ImportReport,
) -> Result<()> {
    if operation.space_id() != space
        || operation.kind() != OperationKind::ReceiveRemoteState
        || canonical_json(&read_report(operation.metadata())?).map_err(invalid)?
            != canonical_json(report).map_err(invalid)?
    {
        return Err(invalid("import identity already used by another operation"));
    }
    let view = reader
        .get_repository_view(operation.resulting_view_id())
        .map_err(invalid)?
        .ok_or_else(|| invalid("import historical View missing"))?;
    for reference in &report.references {
        let name = native_name(reference)?;
        let metadata = if reference.git_ref.starts_with("refs/heads/") {
            let layer_id = layer_id(scope, reference)?;
            let layer = reader
                .get_layer(&layer_id)
                .map_err(invalid)?
                .ok_or_else(|| invalid("import Layer missing"))?;
            if layer.space_id() != space
                || layer.name() != name
                || !view.layer_heads().iter().any(|head| {
                    head.layer_id() == &layer_id && head.step_ids() == [reference.step_id.clone()]
                })
            {
                return Err(invalid("import historical Layer does not match report"));
            }
            layer.metadata().clone()
        } else {
            let marker_id = marker_id(scope, reference)?;
            let marker = reader
                .get_marker(&marker_id)
                .map_err(invalid)?
                .ok_or_else(|| invalid("import Marker missing"))?;
            if marker.space_id() != space
                || marker.name() != name
                || marker.target_step_id() != &reference.step_id
                || !view.marker_ids().contains(&marker_id)
            {
                return Err(invalid("import historical Marker does not match report"));
            }
            marker.metadata().clone()
        };
        if !has_origin(&metadata, &reference_origin(&report.import_id, reference)) {
            return Err(invalid("import reference provenance does not match report"));
        }
    }
    for commit in &report.commits {
        let observation = reader
            .get_step_observation(&observation_id(scope, commit)?)
            .map_err(invalid)?
            .ok_or_else(|| invalid("import observation missing"))?;
        if observation.step_id() != &commit.step_id
            || observation.operation_id() != Some(operation.id())
            || !has_origin(
                observation.metadata(),
                &commit_origin(&report.import_id, commit),
            )
        {
            return Err(invalid("import observation does not match report"));
        }
    }
    Ok(())
}

fn has_origin(metadata: &Metadata, origin: &[(&str, &str)]) -> bool {
    origin
        .iter()
        .all(|(key, value)| metadata_value(metadata, key) == Some(*value))
}
