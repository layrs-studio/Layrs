mod stored_object;
mod temp_dir;

use layrs_client_core::native_scm::*;
use layrs_core::scm::{Chunk, OperationKind, StoreId};
use layrs_store::scm::StoreObjectId;
use layrs_store_local::scm_v1;
use std::fs;
use stored_object::stored_object;
use temp_dir::TempDir;

struct Checkout(TempDir);
impl Checkout {
    fn new() -> Self {
        let root = TempDir::new("workspace");
        fs::write(root.join("hello"), b"hello\0world").unwrap();
        Self(root)
    }
    fn init(&self) -> NativeWorkspace {
        NativeWorkspace::initialize(&self.0, "My project").unwrap()
    }
}

#[test]
fn ignore_rules_preserve_untracked_bytes_and_keep_tracked_files_visible() {
    let checkout = Checkout::new();
    fs::write(
        checkout.0.join(".layrsignore"),
        "node_modules/\n*.tmp\n!important.tmp\n",
    )
    .unwrap();
    fs::create_dir(checkout.0.join("node_modules")).unwrap();
    fs::write(checkout.0.join("node_modules/big"), b"ignored dependency").unwrap();
    fs::write(checkout.0.join("cache.tmp"), b"ignored cache").unwrap();
    fs::write(checkout.0.join("important.tmp"), b"included exception").unwrap();
    let workspace = checkout.init();
    let baseline = workspace.create_marker("baseline", "").unwrap();
    let files = workspace
        .read_step_files(baseline.target_step_id())
        .unwrap();
    assert_eq!(
        files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
        [".layrsignore", "hello", "important.tmp"]
    );
    fs::write(checkout.0.join("cache.tmp"), b"preserve me").unwrap();
    assert!(!workspace.is_dirty().unwrap());
    fs::write(
        checkout.0.join(".layrsignore"),
        "node_modules/\n*.tmp\nhello\n",
    )
    .unwrap();
    fs::write(checkout.0.join("hello"), b"tracked despite ignore").unwrap();
    workspace.capture().unwrap();
    assert!(!workspace.is_dirty().unwrap());
    workspace
        .restore_step(baseline.target_step_id(), Some("hello"))
        .unwrap();
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"hello\0world");
    assert_eq!(
        fs::read(checkout.0.join("cache.tmp")).unwrap(),
        b"preserve me"
    );
    assert!(checkout.0.join("node_modules/big").exists());
}

#[test]
fn repeated_file_content_keeps_each_path_and_is_revalidated_on_later_reads() {
    use layrs_store_local::scm_v1::checkout::CheckoutContent;
    let checkout = Checkout::new();
    fs::write(checkout.0.join("copy"), b"hello\0world").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(checkout.0.join("copy"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let workspace = checkout.init();
    let marker = workspace.create_marker("same-content", "").unwrap();
    let files = workspace.read_step_files(marker.target_step_id()).unwrap();
    assert_eq!(files.len(), 2);
    let projection = workspace
        .read_step_projection(marker.target_step_id())
        .unwrap();
    assert_eq!(
        projection,
        files
            .iter()
            .map(scm_v1::checkout::CheckoutProjectionEntry::from)
            .collect::<Vec<_>>()
    );
    for entry in files {
        let CheckoutContent::File { bytes, executable } = entry.content else {
            panic!("expected file");
        };
        assert_eq!(bytes, b"hello\0world");
        #[cfg(unix)]
        assert_eq!(executable, entry.path == "copy");
        #[cfg(not(unix))]
        assert!(!executable);
    }
    fs::write(checkout.0.join("copy"), b"changed").unwrap();
    assert_eq!(workspace.working_diff().unwrap().len(), 1);
    workspace.capture().unwrap();
    workspace
        .restore_step(marker.target_step_id(), None)
        .unwrap();
    assert_eq!(fs::read(checkout.0.join("copy")).unwrap(), b"hello\0world");
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"hello\0world");
    // A later read must not trust a process-global cache of previously valid CAS.
    let shared = Chunk::whole(b"hello\0world".to_vec()).unwrap();
    stored_object(
        workspace.store_root(),
        &StoreObjectId::ChunkRaw(shared.id().clone()),
    )
    .flip_stored_byte()
    .unwrap();
    assert!(workspace.read_step_files(marker.target_step_id()).is_err());
    // A restore needing the tampered content refuses before writing.
    fs::write(checkout.0.join("copy"), b"edited after tamper").unwrap();
    assert!(workspace
        .restore_step(marker.target_step_id(), None)
        .is_err());
    assert_eq!(
        fs::read(checkout.0.join("copy")).unwrap(),
        b"edited after tamper"
    );
}

#[test]
fn restoring_an_ignored_untracked_collision_refuses_before_writing() {
    let checkout = Checkout::new();
    let workspace = checkout.init();
    let original = workspace.create_marker("original", "").unwrap();
    fs::remove_file(checkout.0.join("hello")).unwrap();
    fs::write(checkout.0.join(".layrsignore"), "hello\n").unwrap();
    workspace.capture().unwrap();
    fs::write(checkout.0.join("hello"), b"external ignored bytes").unwrap();
    assert!(!workspace.is_dirty().unwrap());
    let before = workspace.state().unwrap();
    assert!(workspace
        .restore_step(original.target_step_id(), Some("hello"))
        .is_err());
    assert_eq!(
        fs::read(checkout.0.join("hello")).unwrap(),
        b"external ignored bytes"
    );
    assert_eq!(workspace.state().unwrap().operation, before.operation);
    assert!(!workspace.needs_repair().unwrap());
}

#[test]
fn real_workspace_initialize_capture_reopen_and_discover() {
    let checkout = Checkout::new();
    let workspace = checkout.init();
    assert!(!workspace.is_dirty().unwrap());
    fs::write(checkout.0.join("hello"), b"changed").unwrap();
    assert!(workspace.is_dirty().unwrap());
    assert!(matches!(
        workspace.capture().unwrap(),
        CapturePlan::Change(_)
    ));
    assert!(matches!(
        workspace.capture().unwrap(),
        CapturePlan::Unchanged { .. }
    ));
    fs::create_dir(checkout.0.join("nested")).unwrap();
    let reopened = NativeWorkspace::discover(checkout.0.join("nested")).unwrap();
    assert!(!reopened.is_dirty().unwrap());
    let history = reopened.operations(100).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].kind(), OperationKind::CaptureWorktree);
    assert_eq!(history[1].kind(), OperationKind::Initialize);
    assert!(
        scm_v1::fsck_existing(reopened.store_root(), scm_v1::FsckOptions::default())
            .unwrap()
            .is_clean()
    );
}

#[test]
fn markers_releases_and_layers_are_durable_operations() {
    let checkout = Checkout::new();
    let workspace = checkout.init();
    let marker = workspace
        .create_marker("start", "initial milestone")
        .unwrap();
    workspace.create_layer("experiment").unwrap();
    assert!(workspace.create_layer("experiment").is_err());
    fs::write(checkout.0.join("hello"), b"release contents").unwrap();
    let release = workspace.create_release("1.0.0", "First version").unwrap();
    assert_ne!(release.target_step_id(), marker.target_step_id());
    workspace.hide_marker(marker.id()).unwrap();
    let reopened = NativeWorkspace::open(&checkout.0).unwrap();
    assert!(reopened.markers().unwrap().is_empty());
    assert_eq!(reopened.releases().unwrap(), vec![release]);
    assert_eq!(reopened.state().unwrap().layers.len(), 2);
    assert_eq!(reopened.operations(100).unwrap().len(), 6);
    assert!(reopened.create_release("1.0.0", "duplicate").is_err());
}

#[test]
fn initialize_refuses_existing_metadata_without_modification() {
    let checkout = Checkout::new();
    fs::create_dir(checkout.0.join(".layrs")).unwrap();
    fs::write(checkout.0.join(".layrs/legacy"), b"preserve me").unwrap();
    assert!(NativeWorkspace::initialize(&checkout.0, "No migration").is_err());
    assert_eq!(
        fs::read(checkout.0.join(".layrs/legacy")).unwrap(),
        b"preserve me"
    );
    assert!(!checkout.0.join(".layrs/FORMAT").exists());
    assert!(scm_v1::init(
        checkout.0.join(".layrs"),
        StoreId::parse("store:no").unwrap()
    )
    .is_err());
}

#[test]
fn switch_and_restore_keep_original_history_and_exact_bytes() {
    let checkout = Checkout::new();
    let workspace = checkout.init();
    let first = workspace.create_marker("original", "").unwrap();
    workspace.create_layer("experiment").unwrap();
    workspace.switch_layer("experiment").unwrap();
    fs::write(checkout.0.join("hello"), [0, 255, 99]).unwrap();
    fs::write(checkout.0.join("added"), b"").unwrap();
    workspace.capture().unwrap();
    workspace.switch_layer("main").unwrap();
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"hello\0world");
    assert!(!checkout.0.join("added").exists());
    workspace.switch_layer("experiment").unwrap();
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), [0, 255, 99]);
    assert!(checkout.0.join("added").exists());
    let restored = workspace
        .restore_step(first.target_step_id(), Some("hello"))
        .unwrap();
    assert_ne!(&restored.step_id, first.target_step_id());
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"hello\0world");
    assert!(checkout.0.join("added").exists());
    assert!(!NativeWorkspace::open(&checkout.0)
        .unwrap()
        .is_dirty()
        .unwrap());
    assert!(
        scm_v1::fsck_existing(workspace.store_root(), scm_v1::FsckOptions::default())
            .unwrap()
            .is_clean()
    );
}

#[test]
fn interrupted_materialization_retains_backup_and_blocks_new_capture() {
    use scm_v1::materialize::{MaterializationFaults, MaterializationPoint};
    struct Stop;
    impl MaterializationFaults for Stop {
        fn check(&self, point: MaterializationPoint) -> std::io::Result<()> {
            if point == MaterializationPoint::AfterPath {
                Err(std::io::Error::other("injected process interruption"))
            } else {
                Ok(())
            }
        }
    }
    let checkout = Checkout::new();
    let workspace = checkout.init();
    let marker = workspace.create_marker("old", "").unwrap();
    fs::write(checkout.0.join("hello"), b"valuable new work").unwrap();
    workspace.capture().unwrap();
    let before = workspace.state().unwrap().operation;
    assert!(workspace
        .restore_step_with_faults(marker.target_step_id(), None, &Stop)
        .is_err());
    assert_eq!(workspace.state().unwrap().operation, before);
    let mut store = scm_v1::open_exclusive(workspace.store_root()).unwrap();
    let pending = scm_v1::NativeRecovery::new(&mut store)
        .unwrap()
        .unfinished(workspace.worktree_id())
        .unwrap()
        .unwrap();
    let backup = workspace
        .store_root()
        .join("metadata/repair-backups")
        .join(pending.plan.attempt_folder.unwrap())
        .join("old-0");
    assert_eq!(fs::read(backup).unwrap(), b"valuable new work");
    drop(store);
    assert!(workspace.capture().is_err());
    assert_eq!(workspace.recover().unwrap(), 1);
    assert_eq!(
        fs::read(checkout.0.join("hello")).unwrap(),
        b"valuable new work"
    );
    assert!(!workspace.is_dirty().unwrap());
    assert_eq!(workspace.recover().unwrap(), 0);
}

#[test]
fn recovery_distinguishes_precommit_and_committed_interruptions() {
    use scm_v1::materialize::{MaterializationFaults, MaterializationPoint};
    struct Stop(MaterializationPoint);
    impl MaterializationFaults for Stop {
        fn check(&self, point: MaterializationPoint) -> std::io::Result<()> {
            if point == self.0 {
                Err(std::io::Error::other("crash"))
            } else {
                Ok(())
            }
        }
    }
    for point in [
        MaterializationPoint::AfterJournal,
        MaterializationPoint::BeforeMetadata,
        MaterializationPoint::AfterMetadata,
    ] {
        let checkout = Checkout::new();
        let workspace = checkout.init();
        let marker = workspace.create_marker("initial", "").unwrap();
        fs::write(checkout.0.join("hello"), b"saved work").unwrap();
        workspace.capture().unwrap();
        assert!(workspace
            .restore_step_with_faults(marker.target_step_id(), None, &Stop(point))
            .is_err());
        let reopened = NativeWorkspace::open(&checkout.0).unwrap();
        // The metadata and the completed journal commit together: stopping
        // after that commit leaves nothing to recover.
        assert_eq!(
            reopened.recover().unwrap(),
            usize::from(point != MaterializationPoint::AfterMetadata),
            "point {point:?}"
        );
        assert_eq!(
            fs::read(checkout.0.join("hello")).unwrap(),
            if point == MaterializationPoint::AfterMetadata {
                b"hello\0world".as_slice()
            } else {
                b"saved work".as_slice()
            }
        );
        assert!(!reopened.is_dirty().unwrap());
    }
}

/// Files are staged before the journal. Stopping between staging and the
/// journal leaves no journal and an untouched checkout; the
/// next materialization of the Worktree sweeps the folder no journal names.
#[test]
fn a_stop_after_staging_leaves_no_journal_and_its_folder_is_swept() {
    let checkout = Checkout::new();
    let workspace = checkout.init();
    let marker = workspace.create_marker("initial", "").unwrap();
    fs::write(checkout.0.join("hello"), b"saved work").unwrap();
    workspace.capture().unwrap();
    assert!(workspace
        .restore_step_with_faults(marker.target_step_id(), None, &StopAfterStaging)
        .is_err());
    // No journal, nothing to repair, the checkout as it was; the stopped
    // attempt's folder stays until the Worktree is recovered...
    let reopened = NativeWorkspace::open(&checkout.0).unwrap();
    assert!(!reopened.needs_repair().unwrap());
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"saved work");
    assert!(!reopened.is_dirty().unwrap());
    let left = attempts(&reopened);
    assert_eq!(left.len(), 1, "the stopped attempt's folder: {left:?}");
    assert_eq!(reopened.recover().unwrap(), 0);
    assert!(attempts(&reopened).is_empty(), "swept by the recovery");
    // ...or when its Room is dropped (`room drop` retires the Worktree)...
    assert!(reopened
        .restore_step_with_faults(marker.target_step_id(), None, &StopAfterStaging)
        .is_err());
    assert_eq!(attempts(&reopened).len(), 1);
    // Not while another process writes this Worktree's checkout.
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(reopened.store_root().join("metadata").join(format!(
            "checkout-{}.lock",
            blake3::hash(reopened.worktree_id().as_str().as_bytes()).to_hex()
        )))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&lock).unwrap();
    reopened
        .forget_staged_attempts(reopened.worktree_id().as_str())
        .unwrap();
    assert_eq!(attempts(&reopened).len(), 1, "kept while the lock is held");
    fs2::FileExt::unlock(&lock).unwrap();
    drop(lock);
    reopened
        .forget_staged_attempts(reopened.worktree_id().as_str())
        .unwrap();
    assert!(
        attempts(&reopened).is_empty(),
        "swept for a retired Worktree"
    );
    // ...or materialized again.
    assert!(reopened
        .restore_step_with_faults(marker.target_step_id(), None, &StopAfterStaging)
        .is_err());
    let left = attempts(&reopened);
    assert_eq!(left.len(), 1, "the stopped attempt's folder: {left:?}");
    reopened
        .restore_step(marker.target_step_id(), None)
        .unwrap();
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"hello\0world");
    assert!(
        !attempts(&reopened).contains(&left[0]),
        "swept before staging"
    );
}

/// A direct write killed part way leaves its originals in a folder that no
/// journal names. The Store holds them, so the folder goes with its Room; an
/// edit that no Step holds stays, a change of mode included.
#[test]
fn a_swept_folder_keeps_only_the_originals_no_step_holds() {
    let checkout = Checkout::new();
    let workspace = checkout.init();
    let marker = workspace.create_marker("initial", "").unwrap();
    fs::write(checkout.0.join("hello"), b"saved work").unwrap();
    workspace.capture().unwrap();
    let backups = workspace.store_root().join("metadata/repair-backups");
    let mut edits = vec![
        ("old-0", "saved work", false),
        ("old-1", "in no Step", true),
    ];
    if cfg!(unix) {
        // Tracked as executable, and no longer so.
        edits.push(("old-2-x", "saved work", true));
    }
    assert!(workspace
        .restore_step_with_faults(marker.target_step_id(), None, &StopAfterStaging)
        .is_err());
    let left = backups.join(&attempts(&workspace)[0]);
    for (name, original, _) in &edits {
        fs::write(left.join(name), original).unwrap();
    }
    let sweep = || workspace.forget_staged_attempts(workspace.worktree_id().as_str());
    workspace.recover().unwrap();
    for (name, _, _) in &edits {
        assert!(
            left.join(name).exists(),
            "{name}: the next write puts it back"
        );
    }
    sweep().unwrap();
    for (name, _, stays) in edits {
        assert_eq!(left.join(name).exists(), stays, "{name}");
        let _ = fs::remove_file(left.join(name));
    }
    sweep().unwrap();
    assert!(!left.exists());
}

/// A direct write killed once it had moved its originals: a capture would
/// record each as removed.
#[test]
fn a_capture_puts_back_what_a_killed_write_had_moved() {
    let checkout = Checkout::new();
    let workspace = checkout.init();
    let marker = workspace.create_marker("initial", "").unwrap();
    fs::write(checkout.0.join("other"), b"saved work").unwrap();
    workspace.capture().unwrap();
    assert!(workspace
        .restore_step_with_faults(marker.target_step_id(), None, &StopAfterStaging)
        .is_err());
    let left = workspace
        .store_root()
        .join("metadata/repair-backups")
        .join(&attempts(&workspace)[0]);
    let content = layrs_core::scm::FileId::from_bytes(b"hello\0world");
    let name = blake3::hash(format!("hello\0{content}").as_bytes()).to_hex();
    let original = left.join(format!("old-{}", &name[..32]));
    fs::rename(checkout.0.join("hello"), &original).unwrap();
    assert!(workspace.is_dirty().unwrap());

    fs::write(checkout.0.join("other"), b"more work").unwrap();
    workspace.capture().unwrap();
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"hello\0world");
    let kept = workspace.create_marker("kept", "").unwrap();
    let files = workspace.read_step_files(kept.target_step_id()).unwrap();
    assert_eq!(files.len(), 2);
    assert!(!left.exists());

    // The user's own removal is one.
    fs::remove_file(checkout.0.join("hello")).unwrap();
    workspace.capture().unwrap();
    assert!(!checkout.0.join("hello").exists());
}

/// The index still names the File; its bytes in the Store are damaged.
#[test]
fn a_swept_folder_keeps_the_last_sound_copy_of_a_file() {
    let checkout = Checkout::new();
    let workspace = checkout.init();
    let marker = workspace.create_marker("initial", "").unwrap();
    fs::write(checkout.0.join("hello"), b"saved work").unwrap();
    workspace.capture().unwrap();
    assert!(workspace
        .restore_step_with_faults(marker.target_step_id(), None, &StopAfterStaging)
        .is_err());
    let original = workspace
        .store_root()
        .join("metadata/repair-backups")
        .join(&attempts(&workspace)[0])
        .join("old-0");
    fs::write(&original, b"saved work").unwrap();
    let saved = Chunk::whole(b"saved work".to_vec()).unwrap();
    stored_object(
        workspace.store_root(),
        &StoreObjectId::ChunkRaw(saved.id().clone()),
    )
    .flip_stored_byte()
    .unwrap();
    workspace
        .forget_staged_attempts(workspace.worktree_id().as_str())
        .unwrap();
    assert_eq!(fs::read(original).unwrap(), b"saved work");
}

#[test]
fn a_project_is_found_from_a_file_it_holds() {
    let checkout = Checkout::new();
    let workspace = checkout.init();
    let find = |path: &str| NativeWorkspace::discover(checkout.0.join(path));
    let found = find("hello").unwrap();
    assert_eq!(found.worktree_id(), workspace.worktree_id());
    assert!(find("hello/below").is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&*checkout.0, checkout.0.join("link")).unwrap();
        for path in [
            "hello/",
            "hello/.",
            "hello/..",
            "link",
            "link/hello",
            "link/..",
        ] {
            assert!(find(path).is_err(), "{path}");
        }
    }
}

struct StopAfterStaging;
impl scm_v1::materialize::MaterializationFaults for StopAfterStaging {
    fn check(&self, point: scm_v1::materialize::MaterializationPoint) -> std::io::Result<()> {
        if point == scm_v1::materialize::MaterializationPoint::AfterStaging {
            Err(std::io::Error::other("crash"))
        } else {
            Ok(())
        }
    }
}

/// The attempt folders left in the Store.
fn attempts(workspace: &NativeWorkspace) -> Vec<String> {
    fs::read_dir(workspace.store_root().join("metadata/repair-backups"))
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.contains("-attempt-"))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn recovery_preserves_edits_made_after_interruption() {
    use scm_v1::materialize::{MaterializationFaults, MaterializationPoint};
    struct Stop;
    impl MaterializationFaults for Stop {
        fn check(&self, point: MaterializationPoint) -> std::io::Result<()> {
            if point == MaterializationPoint::AfterPath {
                Err(std::io::Error::other("crash"))
            } else {
                Ok(())
            }
        }
    }
    let interrupted = || {
        let checkout = Checkout::new();
        let workspace = checkout.init();
        let marker = workspace.create_marker("initial", "").unwrap();
        fs::write(checkout.0.join("hello"), b"saved before restore").unwrap();
        workspace.capture().unwrap();
        assert!(workspace
            .restore_step_with_faults(marker.target_step_id(), None, &Stop)
            .is_err());
        (checkout, workspace)
    };
    let (checkout, workspace) = interrupted();
    fs::write(checkout.0.join("hello"), b"edited while repair pending").unwrap();
    assert!(workspace.recover().is_err());
    assert_eq!(
        fs::read(checkout.0.join("hello")).unwrap(),
        b"edited while repair pending"
    );
    // A mode change alone keeps the file's identity, length and
    // modification time: it is an edit all the same, never quarantined.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let (checkout, workspace) = interrupted();
        let hello = checkout.0.join("hello");
        let installed = fs::read(&hello).unwrap();
        fs::set_permissions(&hello, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(workspace.recover().is_err());
        assert_eq!(fs::read(&hello).unwrap(), installed);
        assert_ne!(
            fs::metadata(&hello).unwrap().permissions().mode() & 0o111,
            0
        );
    }
}

#[test]
fn undo_redo_append_operations_and_preserve_intervening_work() {
    let checkout = Checkout::new();
    let workspace = checkout.init();
    fs::write(checkout.0.join("hello"), b"second").unwrap();
    workspace.capture().unwrap();
    let saved = workspace.state().unwrap().operation.id().clone();
    let current = || workspace.state().unwrap().operation.id().clone();
    assert_eq!(workspace.undo().unwrap().operation_id, current());
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"hello\0world");
    assert_eq!(workspace.redo(None).unwrap().operation_id, current());
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"second");
    workspace.undo().unwrap();
    fs::write(checkout.0.join("hello"), b"intervening work").unwrap();
    workspace.capture().unwrap();
    assert!(workspace.redo(None).is_err());
    workspace.redo(Some(&saved)).unwrap();
    assert_eq!(fs::read(checkout.0.join("hello")).unwrap(), b"second");
    let history = workspace.operations(100).unwrap();
    assert_eq!(history.len(), 7);
    assert_eq!(history[0].kind(), OperationKind::Redo);
    assert!(history.iter().any(|op| op.id() == &saved));
    // The undo of a redo chosen after new work gives that work back.
    workspace.undo().unwrap();
    assert_eq!(
        fs::read(checkout.0.join("hello")).unwrap(),
        b"intervening work"
    );
}

#[test]
fn a_refused_redo_can_be_asked_again() {
    let checkout = Checkout::new();
    let [hello, added] = ["hello", "added"].map(|name| checkout.0.join(name));
    fs::write(checkout.0.join(".layrsignore"), "ignored").unwrap();
    let workspace = checkout.init();
    fs::write(&added, "").unwrap();
    workspace.capture().unwrap();
    workspace.undo().unwrap();
    fs::write(&hello, "edit").unwrap();
    fs::create_dir(&added).unwrap();
    fs::write(added.join("ignored"), "in the way").unwrap();
    assert!(workspace.redo(None).is_err());
    fs::remove_dir_all(&added).unwrap();
    workspace.redo(None).unwrap();
    assert!(added.is_file());
    workspace.undo().unwrap();
    assert_eq!(fs::read(&hello).unwrap(), b"edit");
}

#[test]
fn native_diff_preserves_newlines_and_distinguishes_empty_from_absence() {
    let checkout = Checkout::new();
    fs::write(checkout.0.join("hello"), b"one\ntwo\n").unwrap();
    let workspace = checkout.init();
    fs::write(checkout.0.join("hello"), b"one\ninserted\ntwo").unwrap();
    fs::write(checkout.0.join("empty"), b"").unwrap();
    fs::write(checkout.0.join("binary"), [0, 255]).unwrap();
    let changes = workspace.working_diff().unwrap();
    let text = changes.iter().find(|c| c.path == "hello").unwrap();
    assert!(!text.binary);
    assert!(text
        .text_diff
        .as_ref()
        .unwrap()
        .iter()
        .any(|line| line.op == "insert" && line.text == "two"));
    let empty = changes.iter().find(|c| c.path == "empty").unwrap();
    assert_eq!(empty.status, "added");
    assert_eq!(empty.before_bytes, None);
    assert_eq!(empty.after_bytes, Some(0));
    assert!(changes.iter().find(|c| c.path == "binary").unwrap().binary);
    assert_eq!(workspace.operations(100).unwrap().len(), 1);
}
