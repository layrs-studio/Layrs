use super::*;

type Files<'a> = &'a [(&'a str, &'a [u8])];

/// Reverts the resolution of the Conflict that `left` and `right` make in
/// `folder`: it would bring that Conflict back.
fn revert_of_a_resolution(
    folder: &str,
    [base, left, right]: [Files; 3],
) -> MergeResult<InstallationBundle> {
    let mut objects = MergeObjects::default();
    let save = |objects: &mut MergeObjects, files: Files, parents: &[StepId]| {
        let place = |(name, bytes): &(&str, &[u8])| (format!("{folder}{name}"), bytes.to_vec());
        lazy::snapshot(objects, &files.iter().map(place).collect(), parents)
    };
    let base = save(&mut objects, base, &[]);
    let a = save(&mut objects, left, std::slice::from_ref(&base));
    let b = save(&mut objects, right, &[base]);
    let merged = plan(&objects, &[a], &[b]);
    assert_eq!(merged.conflicts().len(), 1);
    install(&mut objects, &merged);
    let resolved = save(&mut objects, left, &[merged.step().id().clone()]);
    plan_replay(
        &objects,
        None,
        &resolved,
        None,
        &resolved,
        true,
        policy(),
        GraphMergeLimits::default(),
    )
}

/// A rewrite leaves no receipt: a server would refuse, in it and in all that
/// follows it, a Conflict that names a Lens or several placements.
#[test]
fn a_rewrite_brings_back_only_a_conflict_that_needs_no_receipt() {
    let lens: [Files; 3] = [
        &[("code.ts", b"zero")],
        &[("code.ts", b"one")],
        &[("code.ts", b"two")],
    ];
    let rename: [Files; 3] = [&[("a", b"same")], &[("b", b"same")], &[("c", b"same")]];
    let whole: [Files; 3] = [&[("a", b"zero")], &[("a", b"one")], &[("a", b"two")]];
    for folder in ["", "src/", "src/deep/"] {
        for refused in [lens, rename] {
            let error = revert_of_a_resolution(folder, refused).unwrap_err();
            assert!(
                error.to_string().contains("only its Weave can record"),
                "{error}"
            );
        }
        let reverted = revert_of_a_resolution(folder, whole).unwrap();
        assert_eq!(reverted.conflicts.len(), 1);
    }
}
