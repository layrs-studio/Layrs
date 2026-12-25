//! Creating a project where another creation stopped, or runs at the same time.
mod temp_dir;

use layrs_client_core::native_scm::NativeWorkspace;
use layrs_core::scm::StoreId;
use layrs_store_local::scm_v1::{self, FormatMarker, FormatState};
use std::{fs, path::Path, sync::Barrier};
use temp_dir::TempDir;

fn folder(name: &str) -> TempDir {
    let root = TempDir::new(name);
    fs::write(root.join("hello"), b"hello").unwrap();
    root
}

fn assert_works(root: &Path) {
    let workspace = NativeWorkspace::open(root).unwrap();
    fs::write(root.join("hello"), b"changed").unwrap();
    workspace.capture().unwrap();
    let report =
        scm_v1::fsck_existing(workspace.store_root(), scm_v1::FsckOptions::default()).unwrap();
    assert!(report.is_clean(), "{:?}", report.findings);
}

/// What a creation killed before it published its marker leaves.
const STAGED_MARKER: &str =
    ".FORMAT.scm-v1-1-0000000000000000000000000000000a-0000000000000000.pending";

#[test]
fn init_starts_over_where_a_creation_stopped_before_its_first_step() {
    let stopped = StoreId::parse("store:stopped").unwrap();
    let marker = FormatMarker::new(stopped.clone(), FormatState::Initializing)
        .canonical_bytes()
        .unwrap();
    type Stop<'a> = &'a dyn Fn(&Path);
    let stops: [(&str, Stop); 3] = [
        ("before its marker", &|store| {
            fs::create_dir(store).unwrap();
            fs::write(store.join(STAGED_MARKER), &marker).unwrap();
        }),
        ("before it was ready", &|store| {
            fs::create_dir(store).unwrap();
            fs::write(store.join("FORMAT"), &marker).unwrap();
        }),
        ("before its first Step", &|store| {
            drop(scm_v1::init(store, stopped.clone()).unwrap());
            fs::write(store.join("native-remote.json"), b"of a clone").unwrap();
        }),
    ];
    for (moment, stop) in stops {
        let root = folder("creation-stopped");
        let store = root.join(".layrs");
        stop(&store);
        if store.join("FORMAT").exists() {
            let refusal = NativeWorkspace::open(&*root).err().unwrap().to_string();
            assert!(refusal.contains("`layrs init`"), "{moment}: {refusal}");
        }
        if let Err(error) = NativeWorkspace::initialize(&*root, "Again") {
            panic!("{moment}: {error}");
        }
        for left in [STAGED_MARKER, "native-remote.json"] {
            assert!(!store.join(left).exists(), "{moment}: {left} stays");
        }
        assert_works(&root);
        assert!(NativeWorkspace::initialize(&*root, "Twice").is_err());
    }
}

#[test]
fn init_refuses_what_only_looks_like_a_staged_marker() {
    for name in [&format!("{STAGED_MARKER}/mine"), ".FORMAT.notes.pending"] {
        let root = folder("creation-lookalike");
        let kept = root.join(".layrs").join(name);
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::write(&kept, b"mine").unwrap();
        assert!(NativeWorkspace::initialize(&*root, "Lookalike").is_err());
        assert_eq!(fs::read(&kept).unwrap(), b"mine");
    }
}

#[test]
fn of_two_creations_at_once_the_acknowledged_one_stays() {
    for _ in 0..10 {
        let root = folder("creation-race");
        let start = Barrier::new(4);
        let created = std::thread::scope(|scope| {
            let runs: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        NativeWorkspace::initialize(&*root, "Race").is_ok()
                    })
                })
                .collect();
            runs.into_iter()
                .map(|run| usize::from(run.join().unwrap()))
                .sum::<usize>()
        });
        assert!(created <= 1, "{created} creations acknowledged");
        if created == 1 {
            assert_works(&root);
        }
    }
}
