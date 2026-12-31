//! Nothing is written into `.git` or `.layrs` under another name of theirs, and
//! a project that recorded such a name can still leave it.
mod temp_dir;

use layrs_client_core::native_scm::*;
#[cfg(windows)]
use layrs_core::scm::refuse_metadata;
use layrs_core::scm::{RepoPath, StepId};
use layrs_store_local::scm_v1::materialize::*;
use std::{fs, io, path::Path};
use temp_dir::TempDir;

/// A Step on the active one, that holds only `files`.
fn step_with(workspace: &NativeWorkspace, files: &[&str]) -> PreparedMutation {
    let client = NativeClient::open(workspace.store_root()).unwrap();
    let mut snapshot = SnapshotBuilder::default();
    for path in files {
        let path = RepoPath::parse(*path).unwrap();
        snapshot.add_file(path, b"recorded", false).unwrap();
    }
    let base = client.capture_base(workspace.worktree_id()).unwrap();
    let stamp = MutationStamp::fresh().unwrap();
    let plan = client.prepare_capture(&base, snapshot.finish().unwrap(), stamp);
    let CapturePlan::Change(change) = plan.unwrap() else {
        panic!("expected a change")
    };
    change
}

/// The active Step, that holds what the folder does.
fn unchanged(workspace: &NativeWorkspace) -> StepId {
    let CapturePlan::Unchanged { step_id } = workspace.capture().unwrap() else {
        panic!("expected no change")
    };
    step_id
}

/// Records a Step that holds only `path`, as an earlier version could. The
/// folder keeps its own files.
fn record(workspace: &NativeWorkspace, path: &str) -> StepId {
    let change = step_with(workspace, &[path]);
    let client = NativeClient::open(workspace.store_root()).unwrap();
    client.accept(&change).unwrap();
    change.step_id().clone()
}

/// Takes the folder from `step`, the active one, to a Step without files, like a
/// merge or a fast-forward: only the paths to remove are read.
fn merge_without(workspace: &NativeWorkspace, step: &StepId, fast_forward: bool) -> io::Result<()> {
    let without = step_with(workspace, &[]);
    apply_checkout(
        &CheckoutTarget {
            store_root: workspace.store_root(),
            store_identity: workspace.store_identity(),
            metadata_identity: workspace.metadata_identity(),
            worktree_id: workspace.worktree_id(),
        },
        &workspace.read_step_projection(step).unwrap(),
        &[],
        without.batch(),
        fast_forward.then(|| without.step_id()),
        &NoMaterializationFaults,
        &mut CheckoutSources {
            files: FileSource::Single(&mut |_, _| unreachable!()),
            chunks: &[],
            read_chunk: &mut |_| unreachable!(),
            end_staging: None,
            session: None,
        },
    )
    .map(drop)
}

fn names(folder: &Path) -> Vec<String> {
    let entries = fs::read_dir(folder).unwrap();
    let mut names: Vec<_> = entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Restores `step`, whose `name` must be refused before anything changes.
fn assert_never_written(workspace: &NativeWorkspace, step: &StepId, name: &str) {
    let operation = || workspace.state().unwrap().operation.id().clone();
    let before = operation();
    for refused in [
        workspace.preview_restore_step(step, None).err(),
        workspace.restore_step(step, None).err(),
    ] {
        let refused = refused.unwrap().to_string();
        assert!(refused.contains(name), "{name}: {refused}");
    }
    assert_eq!(operation(), before, "{name}");
}

#[test]
fn a_recorded_name_can_be_left_but_neither_written_nor_added() {
    let root = TempDir::new("reserved-name");
    fs::write(root.join("notes~1.txt"), b"kept").unwrap();
    let workspace = NativeWorkspace::initialize(&root, "Reserved name").unwrap();
    let step = record(&workspace, "GIT~1/config");
    workspace.capture().unwrap();
    assert!(!workspace.is_dirty().unwrap());

    assert_never_written(&workspace, &step, "GIT~1");
    assert_eq!(names(&root), [".layrs", "notes~1.txt"]);

    let copy = TempDir::new("reserved-name-copy");
    let state = workspace.state().unwrap();
    let layer = state.view.worktrees()[0].active_layer_id().unwrap();
    let refused = workspace.create_worktree(&*copy, layer, &step);
    assert!(refused.err().unwrap().to_string().contains("GIT~1"));
    assert!(names(&copy).is_empty());
    assert_eq!(workspace.list_worktrees().unwrap().len(), 1);

    // A folder that holds the name goes to a Step without it.
    let without = unchanged(&workspace);
    let hold = || {
        root.directory("GIT~1");
        fs::write(root.join("GIT~1/config"), b"recorded").unwrap();
        record(&workspace, "GIT~1/config")
    };
    hold();
    workspace.restore_step(&without, None).unwrap();
    assert_eq!(names(&root), [".layrs", "notes~1.txt"]);
    merge_without(&workspace, &hold(), true).unwrap();
    assert_eq!(names(&root), [".layrs", "notes~1.txt"]);

    // A short name that `.layrs` does not have here, so Windows can create it.
    root.directory("laf781~9");
    let refused = || workspace.capture().err().map(|error| error.to_string());
    // Nothing to record yet.
    assert_eq!(refused(), None);
    fs::write(root.join("laf781~9/new"), b"new").unwrap();
    assert!(refused().unwrap().contains("laf781~9"));
    // Ignored, it is left out, unless an exception takes a file back from it.
    let ignore = |rules: &str| fs::write(root.join(".layrsignore"), rules).unwrap();
    ignore("laf781~9/\n!README.md\n");
    assert_eq!(refused(), None);
    ignore("laf781~9/\n!laf781~9/new\n");
    assert!(refused().unwrap().contains("laf781~9"));
}

/// Stops a write once it has moved an original aside.
struct StopAfterBackup;
impl MaterializationFaults for StopAfterBackup {
    fn check(&self, point: MaterializationPoint) -> io::Result<()> {
        if point == MaterializationPoint::AfterBackup {
            return Err(io::Error::other("interrupted"));
        }
        Ok(())
    }
}

#[test]
fn an_original_goes_back_to_its_folder_and_never_into_the_metadata() {
    let root = TempDir::new("reserved-name-recovery");
    let workspace = NativeWorkspace::initialize(&root, "Recovery").unwrap();
    let without = unchanged(&workspace);
    let folder = root.directory("GIT~1");
    fs::write(folder.join("recorded"), b"recorded").unwrap();
    record(&workspace, "GIT~1/recorded");
    let interrupted = workspace.restore_step_with_faults(&without, None, &StopAfterBackup);
    assert!(interrupted.is_err() && names(&folder).is_empty());

    // Its folder is gone, and the disk opens `.git` by that name since.
    #[cfg(windows)]
    {
        fs::remove_dir(&folder).unwrap();
        let real = root.directory(".git");
        assert_eq!(short_name(&real), "GIT~1");
        let refused = workspace.recover().unwrap_err().to_string();
        assert!(refused.contains("opens `.git`"), "{refused}");
        assert!(names(&real).is_empty());
        fs::remove_dir(&real).unwrap();
    }
    workspace.recover().unwrap();
    assert_eq!(fs::read(folder.join("recorded")).unwrap(), b"recorded");
}

#[cfg(windows)]
#[test]
fn the_short_names_of_a_real_disk_are_never_written() {
    // The names taken before `.git` and `.layrs` exist decide theirs: the
    // first four are numbered, the fifth holds a checksum.
    let taken = |root: &TempDir, count| {
        for spaces in (1..=count).map(|spaces| " ".repeat(spaces)) {
            root.directory(&format!("g{spaces}it"));
            root.directory(&format!("l{spaces}ayrs"));
        }
    };
    for count in 0..=4 {
        let root = TempDir::new("short-names");
        taken(&root, count);
        root.directory(".git");
        let workspace = NativeWorkspace::initialize(&root, "Short names").unwrap();
        for (folder, name, checksum) in
            [(".git", "GIT", "GI2837~1"), (".layrs", "LAYRS", "LAF781~1")]
        {
            let short = short_name(&root.join(folder));
            assert!(
                short.contains('~'),
                "this disk gives no short names, so nothing is proven: run this test on one that \
                 does (`fsutil 8dot3name query`)"
            );
            let numbered = format!("{name}~{}", count + 1);
            assert_eq!(short, if count < 4 { &numbered } else { checksum });
            // The recorded name opens this file, that the folder does not list.
            let path = format!("{short}/inside/recorded");
            let inside = root.directory(&format!("{folder}/inside"));
            let file = inside.join("recorded");
            fs::write(&file, b"recorded").unwrap();
            let step = record(&workspace, &path);
            for fast_forward in [false, true] {
                let refused = merge_without(&workspace, &step, fast_forward).unwrap_err();
                let refused = refused.to_string();
                assert!(refused.contains(&format!("opens `{folder}`")), "{refused}");
            }
            assert!(file.exists(), "{short}");
            fs::remove_dir_all(&inside).unwrap();
            workspace.capture().unwrap();
            assert_never_written(&workspace, &step, &short);
            assert!(!inside.exists(), "{short}");
        }
    }

    // Spelled otherwise, `.git` has a checksum that the rule does not hold: the
    // folder is recognized when it is opened, before any file moves.
    let root = TempDir::new("short-names");
    fs::write(root.join("kept"), b"kept").unwrap();
    taken(&root, 4);
    let real = root.directory(".GIT");
    let workspace = NativeWorkspace::initialize(&root, "Other spelling").unwrap();
    let short = short_name(&real);
    assert!(
        short.contains('~') && refuse_metadata(&short).is_ok(),
        "{short}"
    );
    let step = record(&workspace, &format!("{short}/recorded"));
    let refused = workspace.restore_step(&step, None).unwrap_err().to_string();
    assert!(refused.contains("opens `.git`"), "{refused}");
    assert!(root.join("kept").exists() && !workspace.needs_repair().unwrap());
    assert!(names(&real).is_empty(), "{short}");
}

#[cfg(windows)]
fn short_name(path: &Path) -> String {
    use std::{ffi::OsString, os::windows::ffi::*, path::PathBuf};
    #[link(name = "kernel32")]
    extern "system" {
        fn GetShortPathNameW(long: *const u16, short: *mut u16, length: u32) -> u32;
    }
    let long: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut short = [0; 1024];
    // SAFETY: both buffers are live, and `long` ends with a NUL.
    let length = unsafe { GetShortPathNameW(long.as_ptr(), short.as_mut_ptr(), 1024) } as usize;
    assert!((1..1024).contains(&length), "no short path: {length}");
    let short = PathBuf::from(OsString::from_wide(&short[..length]));
    short.file_name().unwrap().to_str().unwrap().to_owned()
}
