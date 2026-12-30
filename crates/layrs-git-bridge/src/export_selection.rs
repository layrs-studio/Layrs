use super::*;

/// Canonicalize the scope before constructing the existing v1 checkpoint.
/// Order is immaterial; duplicates are an input error, never silently dropped.
pub(super) fn normalize(mut mode: ExportMode) -> Result<ExportMode> {
    let references = match &mut mode {
        ExportMode::History => return Ok(mode),
        ExportMode::Snapshot { reference, .. } => std::slice::from_mut(reference),
        ExportMode::SelectedHistory { references } => references.as_mut_slice(),
    };
    if references.is_empty() {
        return Err(invalid("empty export reference selection"));
    }
    references
        .iter()
        .try_for_each(|name| valid_reference(name))?;
    references.sort();
    if references.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(invalid("duplicate export reference selection"));
    }
    if canonical_json(&mode).map_err(invalid)?.len() > MAX_CHECKPOINT {
        return Err(checkpoint_too_long());
    }
    Ok(mode)
}
