use super::*;

type Files<'a> = &'a [(&'a str, &'a [u8])];

/// Resolves the Conflict that `left` and `right` make in `folder` as `right`, then
/// reverts that resolution, which would bring the Conflict back, or the Weave
/// that made it.
fn revert_after_a_resolution(
    folder: &str,
    [base, left, right]: [Files; 3],
    of_the_weave: bool,
) -> MergeResult<InstallationBundle> {
    let mut objects = MergeObjects::default();
    let save = |objects: &mut MergeObjects, files: Files, parents: &[StepId]| {
        let place = |(name, bytes): &(&str, &[u8])| (format!("{folder}{name}"), bytes.to_vec());
        lazy::snapshot(objects, &files.iter().map(place).collect(), parents)
    };
    let base = save(&mut objects, base, &[]);
    let a = save(&mut objects, left, std::slice::from_ref(&base));
    let b = save(&mut objects, right, &[base]);
    let merged = plan(&objects, std::slice::from_ref(&a), &[b]);
    assert_eq!(merged.conflicts().len(), 1);
    install(&mut objects, &merged);
    let woven = merged.step().id();
    let resolved = save(&mut objects, right, std::slice::from_ref(woven));
    let (reverted, mainline) = if of_the_weave {
        (woven, Some(&a))
    } else {
        (&resolved, None)
    };
    plan_replay(
        &objects,
        None,
        reverted,
        mainline,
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
    let refused = |folder, files, of_the_weave| {
        let error = revert_after_a_resolution(folder, files, of_the_weave).unwrap_err();
        let error = error.to_string();
        assert!(error.contains("only be recorded by its Weave"), "{error}");
    };
    for folder in ["", "src/", "src/deep/"] {
        refused(folder, lens, false);
        refused(folder, rename, false);
        let reverted = revert_after_a_resolution(folder, whole, false).unwrap();
        assert_eq!(reverted.conflicts.len(), 1);
    }
    refused("", lens, true);
    refused("", rename, true);
}
