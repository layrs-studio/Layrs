//! Undoes a first checkout: what it wrote moves beside the folder.
use super::fresh::{foreign_entries, is_fresh};
use super::*;

/// A short, stable tag of the attempt for its quarantine folder name.
pub(super) fn quarantine_tag(batch_digest: &str, recovery_id: &RecoveryId) -> String {
    let digest: String = batch_digest
        .rsplit(':')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(12)
        .collect();
    let attempt = recovery_id.as_str().rsplit(':').next().unwrap_or("0");
    format!("{digest}-{attempt}")
}

/// Moves every entry of the checkout but `.layrs` into the sibling folder
/// `.<name>.layrs-abandoned-<tag>` on the same volume, never deleting.
/// Idempotent: a rerun moves what an interrupted run left.
pub(super) fn quarantine(
    checkout_root: &str,
    identity: &str,
    tag: &str,
    tick: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let root = Path::new(checkout_root);
    let checkout = open_checkout(checkout_root, identity)?;
    let names = foreign_entries(&checkout, root, usize::MAX - 1)?;
    if names.is_empty() {
        return Ok(());
    }
    let (Some(parent_path), Some(name)) = (root.parent(), root.file_name()) else {
        return Err(error(
            "the Worktree folder has no parent for its quarantine",
        ));
    };
    let name = name
        .to_str()
        .ok_or_else(|| error("checkout folder name is not UTF-8"))?;
    let folder = format!(".{name}.layrs-abandoned-{tag}");
    let parent = PinnedDirectory::open(parent_path)?;
    let destination = parent.ensure_child(folder.as_ref())?;
    if !destination.same_volume(&checkout) {
        return Err(error("quarantine folder is on another volume"));
    }
    for entry in &names {
        tick()?;
        checkout.verify_path_identity()?;
        let full = root.join(entry);
        let kind = fs::symlink_metadata(&full)?.file_type();
        let collided = if kind.is_dir() {
            let identity = checkout
                .open_child_for_traversal(entry.as_ref())?
                .identity_token();
            checkout.move_child_directory(
                entry.as_ref(),
                &identity,
                &destination,
                entry.as_ref(),
            )?
        } else {
            checkout
                .open_leaf(entry.as_ref())?
                .rename_to(&destination, entry.as_ref())?
        };
        if collided {
            return Err(error(format!(
                "quarantine folder {folder} already holds {entry}; both are kept"
            )));
        }
    }
    checkout.sync()?;
    destination.sync()?;
    if !is_fresh(&checkout, root)? {
        return Err(error(
            "the Worktree folder gained entries during its quarantine",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quarantine_tag_is_short_and_names_the_attempt() {
        assert_eq!(
            quarantine_tag(
                "blake3:0123456789abcdef0123",
                &RecoveryId::parse("recovery:x:attempt:3").unwrap()
            ),
            "0123456789ab-3"
        );
    }
}
