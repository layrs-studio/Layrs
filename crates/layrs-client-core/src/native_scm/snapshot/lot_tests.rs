//! Captures whose new content does not fit in one lot.
use super::content::TEST_LOT;
use super::*;
use crate::native_scm::temp_dir::TempDir;
use crate::native_scm::{worktree_operations::own_worktree, NativeWorkspace, RestoreExpectation};
use layrs_core::scm::{CaptureReason, Chunk, ChunkingDescriptor, RepoPath};
use layrs_store_local::scm_v1::checkout::{CheckoutContent, ReadContent};
use layrs_store_local::scm_v1::{self, FsckOptions};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Small files in more folders than a scan keeps open, an empty one, two equal
/// ones, and one of several chunks.
fn write_folder(root: &Path, version: &str) {
    for folder in 0..40 {
        let folder = root.join(format!("a/{folder:02}"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("file"), format!("{version} of {folder:?}")).unwrap();
        fs::write(folder.join("same"), version).unwrap();
    }
    fs::write(root.join("empty"), b"").unwrap();
    fs::write(
        root.join("large"),
        [version.as_bytes(), &distinct(3)].concat(),
    )
    .unwrap();
}

/// So many MiB, each of other bytes.
fn distinct(mebibytes: u32) -> Vec<u8> {
    (0..mebibytes << 18).flat_map(u32::to_le_bytes).collect()
}

/// How many packs were written in the Store of `root`.
fn packs(root: &Path) -> i64 {
    let database = root.join(".layrs/metadata/layrs.sqlite3");
    let database = rusqlite::Connection::open(database).unwrap();
    let count = "SELECT max(pack_seq) FROM cas_packs";
    database.query_row(count, [], |row| row.get(0)).unwrap()
}

/// The files and the links of `folder`, but those of its Store.
fn paths(folder: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(folder).unwrap().map(|entry| entry.unwrap()) {
        if entry.file_type().unwrap().is_dir() && entry.file_name() != ".layrs" {
            paths.extend(self::paths(&entry.path()));
        } else if entry.file_name() != ".layrs" {
            paths.push(entry.path());
        }
    }
    paths
}

fn assert_holds(workspace: &NativeWorkspace, folder: &Path) {
    let report = scm_v1::fsck_existing(workspace.store_root(), FsckOptions::default()).unwrap();
    assert!(report.is_clean(), "{:?}", report.findings);
    assert_same_files(workspace, folder);
}

fn assert_same_files(workspace: &NativeWorkspace, folder: &Path) {
    let state = workspace.state().unwrap();
    let step = crate::native_scm::references::base_step(&state).unwrap();
    let files = workspace.read_step_files(&step).unwrap();
    let held: BTreeSet<_> = files.iter().map(|file| folder.join(&file.path)).collect();
    assert_eq!(held, paths(folder).into_iter().collect());
    for file in files {
        let path = folder.join(&file.path);
        match file.content {
            CheckoutContent::File { bytes, .. } => {
                assert_eq!(fs::read(&path).unwrap(), bytes, "{}", file.path);
            }
            CheckoutContent::Symlink { target } => {
                assert_eq!(fs::read_link(&path).unwrap(), Path::new(&target));
            }
        }
    }
}

#[test]
fn a_folder_larger_than_a_lot_is_captured_whole() {
    let root = TempDir::new("capture-lots");
    let workspace = NativeWorkspace::initialize(&*root, "Lots").unwrap();
    let first = packs(&root);
    TEST_LOT.set(Some((8, u64::MAX)));
    write_folder(&root, "first");
    workspace.capture().unwrap();
    let second = packs(&root);
    assert!(second > first + 5, "not in lots");
    assert_holds(&workspace, &root);
    // With the caches gone, and every file read.
    fs::remove_file(root.join(".layrs/metadata/derived.sqlite3")).unwrap();
    write_folder(&root, "second");
    workspace
        .capture_verifying_all(CaptureReason::ManualSnapshot)
        .unwrap();
    assert!(packs(&root) > second + 5, "not in lots");
    assert_holds(&workspace, &root);
}

/// It is stored at once, after the whole folder is read.
#[test]
fn a_first_capture_larger_than_a_lot_is_whole() {
    let root = TempDir::new("first-capture");
    write_folder(&root, "first");
    TEST_LOT.set(Some((8, u64::MAX)));
    let workspace = NativeWorkspace::initialize(&*root, "First").unwrap();
    assert_holds(&workspace, &root);
}

/// Links fill a lot while the last small files, which come after them, are not
/// stored: the Store refuses their content without their manifests.
#[cfg(unix)]
#[test]
fn links_and_small_files_share_their_lots() {
    let link = |root: &Path, version: &str| {
        for index in 0..20 {
            let target = format!("{version} {index}");
            std::os::unix::fs::symlink(target, root.join(format!("{version}-{index}"))).unwrap();
        }
        fs::write(root.join("z.txt"), version).unwrap();
    };
    let root = TempDir::new("link-lots");
    let workspace = NativeWorkspace::initialize(&*root, "Links").unwrap();
    write_folder(&root, "first");
    link(&root, "first");
    TEST_LOT.set(Some((8, u64::MAX)));
    workspace.capture().unwrap();
    assert_holds(&workspace, &root);
    link(&root, "second");
    workspace.capture().unwrap();
    assert_holds(&workspace, &root);
}

/// A few folders with much new content: only those are built.
#[test]
fn many_new_files_in_one_folder_come_in_lots() {
    let root = TempDir::new("one-folder-lots");
    write_folder(&root, "first");
    let workspace = NativeWorkspace::initialize(&*root, "Lots").unwrap();
    let first = packs(&root);
    TEST_LOT.set(Some((8, u64::MAX)));
    for index in 0..100 {
        fs::write(root.join(format!("a/00/new-{index}")), format!("{index}")).unwrap();
    }
    workspace.capture().unwrap();
    assert!(packs(&root) > first + 3, "not in lots");
    assert_holds(&workspace, &root);
}

#[test]
fn one_large_file_comes_in_lots() {
    let root = TempDir::new("large-lots");
    let workspace = NativeWorkspace::initialize(&*root, "Lots").unwrap();
    let first = packs(&root);
    fs::write(root.join("large"), distinct(20)).unwrap();
    TEST_LOT.set(Some((usize::MAX, 4 << 20)));
    workspace.capture().unwrap();
    assert!(packs(&root) > first + 2, "not in lots");
    assert_holds(&workspace, &root);
}

/// Its preview keeps nothing, and holds back no command that reads the Store.
#[test]
fn a_restore_stores_the_folder_and_its_preview_does_not() {
    let root = TempDir::new("restore-lots");
    write_folder(&root, "first");
    let workspace = NativeWorkspace::initialize(&*root, "Restore").unwrap();
    let state = workspace.state().unwrap();
    let first = crate::native_scm::references::base_step(&state).unwrap();
    write_folder(&root, "second");
    workspace.capture().unwrap();
    write_folder(&root, "third");
    TEST_LOT.set(Some((8, u64::MAX)));
    let held = packs(&root);
    let reading = workspace.open_store().unwrap();
    let operation = state.operation.id();
    let view = workspace.preview_restore_operation(operation).unwrap();
    let preview = workspace.preview_restore_step(&first, None).unwrap();
    drop(reading);
    assert_eq!(view.changes.len(), preview.changes.len());
    assert_eq!(packs(&root), held);
    workspace
        .restore_step_guarded(&first, None, &preview.expected)
        .unwrap();
    assert!(packs(&root) > held + 5, "not in lots");
    assert_eq!(fs::read(root.join("a/00/same")).unwrap(), b"first");
    assert_holds(&workspace, &root);
}

/// The folder still holds what it held.
#[test]
fn a_full_capture_stores_a_lost_lot_again() {
    let root = TempDir::new("lost-lot");
    let workspace = NativeWorkspace::initialize(&*root, "Lost").unwrap();
    // Each lot stays in the pack it came in.
    let store = root.join(".layrs");
    scm_v1::set_consolidation_budget(&store, Some(1));
    let lost = packs(&root) + 2;
    fs::write(root.join("large"), distinct(20)).unwrap();
    TEST_LOT.set(Some((usize::MAX, 4 << 20)));
    workspace.capture().unwrap();
    drop(workspace);
    let database = rusqlite::Connection::open(store.join("metadata/layrs.sqlite3")).unwrap();
    let name = "SELECT name FROM cas_packs WHERE pack_seq = ?1";
    let name: String = database.query_row(name, [lost], |row| row.get(0)).unwrap();
    drop(database);
    fs::remove_file(store.join("objects/packs").join(name)).unwrap();
    scm_v1::forget_loaded_packs();
    let workspace = NativeWorkspace::open(&*root).unwrap();
    assert!(!scm_v1::fsck_existing(&store, FsckOptions::default())
        .unwrap()
        .is_clean());
    workspace
        .capture_verifying_all(CaptureReason::ManualSnapshot)
        .unwrap();
    assert_same_files(&workspace, &root);
}

/// On a conflict, or after a preview that is no longer current.
#[test]
fn a_command_refused_beforehand_stores_nothing() {
    let root = TempDir::new("refused-lots");
    write_folder(&root, "first");
    let workspace = NativeWorkspace::initialize(&*root, "Refused").unwrap();
    let base = || {
        let state = workspace.state().unwrap();
        let step = crate::native_scm::references::base_step(&state).unwrap();
        (state.operation.id().clone(), step)
    };
    let (operation, first) = base();
    write_folder(&root, "second");
    workspace.capture().unwrap();
    let (_, second) = base();
    let of_step = workspace.preview_restore_step(&first, None).unwrap();
    let of_view = workspace.preview_restore_operation(&operation).unwrap();
    let refused = |of_view: &RestoreExpectation, version: &str| {
        write_folder(&root, version);
        let held = packs(&root);
        let step = workspace.restore_step_guarded(&first, None, &of_step.expected);
        assert!(matches!(step, Err(NativeClientError::StaleCapture)));
        let view = workspace.restore_operation_guarded(&operation, of_view);
        assert!(view.is_err());
        assert_eq!(packs(&root), held);
    };
    TEST_LOT.set(Some((8, u64::MAX)));
    // The folder changed, then the project too.
    refused(&of_view.expected, "third");
    workspace.capture().unwrap();
    refused(&of_view.expected, "fourth");

    write_folder(&root, "third");
    let revert = workspace.prepare_revert(&second, None).unwrap();
    assert!(!revert.conflicts().is_empty());
    workspace.apply_rewrite(&revert).unwrap();
    write_folder(&root, "fourth");
    let of_view = workspace.preview_restore_operation(&operation).unwrap();
    refused(&of_view.expected, "fourth");
    let held = packs(&root);
    assert!(workspace.capture().is_err());
    let all = workspace.capture_verifying_all(CaptureReason::ManualSnapshot);
    assert!(all.is_err());
    assert_eq!(packs(&root), held);
}

/// Most of a folder's content, then a name that is refused once the scan reaches
/// it.
fn write_refused(root: &Path) -> PathBuf {
    write_folder(root, "first");
    for index in 0..100 {
        let file = root.join(format!("a/00/{index}"));
        fs::write(file, format!("{index}")).unwrap();
    }
    let refused = root.join("a/99-cafe\u{301}");
    fs::write(&refused, b"").unwrap();
    refused
}

#[test]
fn a_capture_that_stopped_goes_on_with_the_lots_it_stored() {
    let root = TempDir::new("stopped-lots");
    let workspace = NativeWorkspace::initialize(&*root, "Lots").unwrap();
    let first = packs(&root);
    TEST_LOT.set(Some((8, u64::MAX)));
    let refused = write_refused(&root);
    let error = workspace.capture().err().unwrap();
    assert!(error.to_string().contains("not Unicode NFC"), "{error}");
    let stopped = packs(&root);
    assert!(stopped > first + 3, "not in lots");
    fs::remove_file(&refused).unwrap();
    workspace.capture().unwrap();
    assert!(packs(&root) - stopped < stopped - first, "started over");
    assert_holds(&workspace, &root);
}

/// As the result of a text merge, which is not cut.
#[test]
fn reading_again_a_file_held_in_another_form_stores_nothing() {
    let root = TempDir::new("other-form");
    let workspace = NativeWorkspace::initialize(&*root, "Imported").unwrap();
    let space = workspace.state().unwrap().space.id().clone();
    for file in 0..10_u8 {
        let bytes = [vec![file; 1 << 20], vec![file + 100; 1 << 20]].concat();
        fs::write(root.join(format!("{file}")), &bytes).unwrap();
        let chunk = Chunk::new(bytes).unwrap();
        let single = ChunkingDescriptor::single();
        let manifest = FileManifest::from_chunks(single, std::slice::from_ref(&chunk)).unwrap();
        let mut lot = Lot {
            objects: vec![CanonicalObject::FileManifest(manifest)],
            ..Lot::default()
        };
        lot.chunks.insert(&chunk).unwrap();
        workspace.client.store_lot(&space, lot).unwrap();
    }
    workspace.capture().unwrap();
    let held = packs(&root);
    workspace
        .capture_verifying_all(CaptureReason::ManualSnapshot)
        .unwrap();
    assert_eq!(packs(&root), held);
    assert_holds(&workspace, &root);
}

/// The Space holds `copies` in smaller chunks: what is read of them is not stored,
/// wherever a lot ends. `longer` begins as the first of them, and fills a lot alone.
#[test]
fn a_lot_holds_no_chunk_of_a_file_held_in_another_form() {
    let read = |bytes: &[u8]| {
        let chunks: Vec<_> = bytes
            .chunks(1 << 20)
            .map(|bytes| Chunk::new(bytes).unwrap())
            .collect();
        let chunking = ChunkingDescriptor::deterministic_fixed(1 << 20).unwrap();
        let manifest = FileManifest::from_chunks(chunking, &chunks).unwrap();
        (chunks, ReadContent::File(manifest.into(), None))
    };
    let all = distinct(15);
    let (longer, longer_file) = read(&all);
    let root = TempDir::new("other-form-lots");
    let workspace = NativeWorkspace::initialize(&*root, "Copies").unwrap();
    let space = workspace.state().unwrap().space.id().clone();
    let mut held = SnapshotBuilder::default();
    let copies = all.chunks(3 << 20);
    for (index, bytes) in copies.clone().enumerate() {
        let path = RepoPath::parse(format!("{index}")).unwrap();
        held.add_file(path, bytes, false).unwrap();
    }
    let mut store = |lot| workspace.client.store_lot(&space, lot);
    store(Lot {
        objects: held.finish().unwrap().objects,
        ..Lot::default()
    })
    .unwrap();

    let known = packs(&root);
    TEST_LOT.set(Some((8, u64::MAX)));
    let content = CapturedContent::new(|| workspace.client.space_content(&space));
    let mut content = content.in_lots(&mut store);
    let mut add = |read| content.add(read).unwrap();
    add(ReadContent::Chunk(longer[0].clone()));
    for (chunks, file) in copies.map(read) {
        chunks
            .into_iter()
            .map(ReadContent::Chunk)
            .for_each(&mut add);
        add(file);
    }
    assert_eq!(packs(&root), known);
    let rest = longer[1..].iter().cloned();
    rest.map(ReadContent::Chunk).for_each(&mut add);
    assert!(packs(&root) > known, "not in lots");
    add(longer_file);
    content.store_lot(&mut BTreeMap::new()).unwrap();
}

/// The folder changed after the command had looked at it.
#[test]
fn a_restore_refused_at_its_end_leaves_no_step() {
    let root = TempDir::new("late-lots");
    write_folder(&root, "first");
    let workspace = NativeWorkspace::initialize(&*root, "Late").unwrap();
    let base = workspace
        .client
        .capture_base(workspace.worktree_id())
        .unwrap();
    let before = workspace.state().unwrap();
    let looked_at = own_worktree(&before)
        .unwrap()
        .materialized_tree_id()
        .unwrap();
    write_folder(&root, "second");
    let held = packs(&root);
    TEST_LOT.set(Some((8, u64::MAX)));
    let refused = workspace.capture_expected(&base, looked_at).err().unwrap();
    assert!(matches!(refused, NativeClientError::StaleCapture));
    let stored = packs(&root) - held;
    assert!(stored > 5, "not in lots");
    let after = workspace.state().unwrap();
    assert_eq!(after.operation.id(), before.operation.id());
    workspace.capture().unwrap();
    assert!(packs(&root) - held - stored < stored, "started over");
    assert_holds(&workspace, &root);
}
