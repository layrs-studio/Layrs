//! What the deletion of a virtual Room's folder would lose, once its host stopped.
use super::super::{
    restore::read_file,
    rooms::{is_empty_folder, LostWithFolder},
};
use super::capture::{ignore_filter, vouch, KeptOut};
use super::*;
use layrs_vfs::{list_left_root, ListedFile};
use scm_v1::{
    change_index::ChangeIndex,
    checkout::{CheckoutProjectionContent, CheckoutProjectionEntry},
};
use std::collections::BTreeMap;

/// What the folder at `root` holds and `kept` does not. No provider answers for its
/// files any more: a placeholder is judged by its listing and by the `index` of the
/// last capture, and a file is read only if that does not tell.
pub(in crate::native_scm) fn lost_with_left_root(
    workspace: &NativeWorkspace,
    root: &Path,
    kept: Vec<CheckoutProjectionEntry>,
    index: Option<&ChangeIndex>,
) -> Result<LostWithFolder> {
    let files = kept.iter().filter_map(|entry| match &entry.content {
        CheckoutProjectionContent::File { file_id, .. } => Some((entry.path.clone(), file_id)),
        CheckoutProjectionContent::Symlink { .. } => None,
    });
    let files: BTreeMap<_, _> = files.collect();
    // Rules changed since the capture are a change themselves.
    let rules = match files.get(".layrsignore") {
        Some(id) => {
            let store = workspace.open_store()?;
            read_file(&NativeScmReader::new(&store)?, id)?
        }
        None => match std::fs::read(root.join(".layrsignore")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            read => read?,
        },
    };
    let left_out = KeptOut::default();
    let filter = ignore_filter(&rules, &mut || Ok(kept.clone()))?;
    let filter = filter.map(|filter| left_out.noting(filter));
    let listing = list_left_root(root, filter.as_ref())
        .map_err(|error| provider_stage("list the folder to delete", error))?;
    let mut lost = LostWithFolder::default();
    for (path, listed) in &listing {
        let is_kept = match files.get(path) {
            Some(id) => holds(root, path, listed, index, id)?,
            None => false,
        };
        if !is_kept {
            lost.changed.push(path.clone());
        }
    }
    for path in left_out.paths().iter() {
        if !is_empty_folder(&root.join(path))? {
            lost.left_out.push(path.clone());
        }
    }
    Ok(lost)
}

/// Whether the file at `path` still holds the content `id`.
fn holds(
    root: &Path,
    path: &str,
    listed: &ListedFile,
    index: Option<&ChangeIndex>,
    id: &FileId,
) -> Result<bool> {
    if let Some(index) = index {
        if vouch(index, &RepoPath::parse(path)?, listed).is_some() {
            return Ok(index.entry(path).is_some_and(|entry| entry.file_id == *id));
        }
    }
    // Only the provider could give the rest of it.
    if listed.placeholder.is_some_and(|file| file.partial) {
        return Ok(false);
    }
    let mut hash = FileIdHasher::new();
    let mut file = std::fs::File::open(root.join(path))?;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match io::Read::read(&mut file, &mut buffer)? {
            0 => return Ok(hash.finish() == *id),
            read => hash.update(&buffer[..read]),
        }
    }
}
