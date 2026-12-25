//! What each path becomes when a capture is replayed on a new remote head.
use super::*;

/// A partial checkout does not hold the Lens modules of its project, so a file
/// changed on both sides is never merged here: it stays an explicit choice.
pub(super) fn reconcile(
    path: &RepoPath,
    base: Option<CapturedFile>,
    local: Option<CapturedFile>,
    remote: Option<CapturedFile>,
) -> ProjectionMergeFile {
    let (conflict, automatic) = if local == base {
        (false, remote.clone())
    } else if remote == base || local == remote {
        (false, local.clone())
    } else {
        (true, None)
    };
    ProjectionMergeFile {
        path: path.clone(),
        base,
        local,
        remote,
        conflict,
        automatic,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(bytes: &[u8]) -> Option<CapturedFile> {
        Some(CapturedFile {
            file_id: FileId::from_bytes(bytes),
            bytes: bytes.len() as u64,
            executable: false,
        })
    }
    fn plan(
        base: &Option<CapturedFile>,
        local: &Option<CapturedFile>,
        remote: &Option<CapturedFile>,
    ) -> (bool, Option<CapturedFile>) {
        let path = RepoPath::parse("file.txt").unwrap();
        let row = reconcile(&path, base.clone(), local.clone(), remote.clone());
        assert_eq!(
            (&row.base, &row.local, &row.remote),
            (base, local, remote),
            "every variant stays available"
        );
        (row.conflict, row.automatic)
    }

    #[test]
    fn a_path_changed_on_one_side_follows_that_side() {
        let (base, changed, empty) = (file(b"base"), file(b"changed"), file(b""));
        let executable = base.clone().map(|file| CapturedFile {
            executable: true,
            ..file
        });
        for changed in [&changed, &empty, &executable, &None] {
            assert_eq!(plan(&base, changed, &base), (false, changed.clone()));
            assert_eq!(plan(&base, &base, changed), (false, changed.clone()));
            assert_eq!(plan(&base, changed, changed), (false, changed.clone()));
        }
        assert_eq!(plan(&None, &None, &empty), (false, empty));
    }

    #[test]
    fn a_path_changed_on_both_sides_is_a_choice_even_when_the_edits_are_apart() {
        let base = file(b"a\nb\nc\n");
        let (local, remote) = (file(b"A\nb\nc\n"), file(b"a\nb\nC\n"));
        assert_eq!(plan(&base, &local, &remote), (true, None));
        assert_eq!(plan(&base, &local, &None), (true, None));
        assert_eq!(plan(&base, &None, &remote), (true, None));
        assert_eq!(plan(&None, &local, &remote), (true, None));
    }
}
