use layrs_core::scm::{FileId, RepoPathComponent, Tree, TreeEntry, TreeEntryTarget};
use layrs_store_local::scm_v1::checkout::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::Path,
};

mod common;
use common::TestRoot;

fn limits() -> CheckoutLimits {
    CheckoutLimits {
        max_entries: 100,
        max_depth: 10,
        max_file_bytes: 4 * 1024 * 1024,
        max_total_bytes: 8 * 1024 * 1024,
    }
}
/// The projection of the plain files `paths` of `root`.
fn projected(root: &Path, paths: &[impl AsRef<str>]) -> Vec<CheckoutProjectionEntry> {
    let entry = |path: &str| {
        let bytes = fs::read(root.join(path)).unwrap();
        CheckoutProjectionEntry {
            path: path.into(),
            content: CheckoutProjectionContent::File {
                file_id: FileId::from_bytes(&bytes),
                byte_length: bytes.len() as u64,
                executable: false,
            },
        }
    };
    paths.iter().map(|path| entry(path.as_ref())).collect()
}
#[test]
fn streaming_scan_rejects_continuous_changes_and_checks_limits_before_content() {
    let root = TestRoot::created("scan");
    let path = root.0.join("changing.bin");
    fs::write(&path, vec![3; 2 * 1024 * 1024]).unwrap();
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let mut calls = 0;
    let error = reader
        .capture_streaming(
            limits(),
            &BTreeSet::new(),
            &mut |_| {
                calls += 1;
                let mut file = fs::OpenOptions::new().append(true).open(&path)?;
                file.write_all(b"changed")?;
                Ok(())
            },
            &mut || Ok(()),
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert!(calls >= 3);
    let mut bounds = limits();
    bounds.max_file_bytes = 1024;
    assert!(
        reader
            .capture_streaming(
                bounds,
                &BTreeSet::new(),
                &mut |_| panic!("limits before content"),
                &mut || Ok(())
            )
            .is_err()
    );
}

/// What is deleted between its listing and its reading only costs another pass.
#[cfg(unix)]
#[test]
fn a_link_deleted_during_a_capture_is_left_out_of_it() {
    let root = TestRoot::created("deleted-link");
    fs::write(root.0.join("a"), b"kept").unwrap();
    std::os::unix::fs::symlink("a", root.0.join("link")).unwrap();
    let mut calls = 0;
    // Once before the pass, then before each listed entry.
    let mut delete_link_once_listed = || {
        calls += 1;
        match calls {
            2 => fs::remove_file(root.0.join("link")),
            _ => Ok(()),
        }
    };
    let (entries, _) = CheckoutReader::open(&root.0, None)
        .unwrap()
        .capture_streaming(
            limits(),
            &BTreeSet::new(),
            &mut |_| Ok(()),
            &mut delete_link_once_listed,
        )
        .unwrap();
    assert_eq!(entries, projected(&root.0, &["a"]));
}

/// One name among thousands is found from the refusal.
#[cfg(unix)]
#[test]
fn a_refused_capture_names_the_entry() {
    use std::os::unix::ffi::OsStrExt;
    for (name, shown) in [
        (&b"bad\xff"[..], "folder/bad\u{fffd}"),
        ("e\u{301}".as_bytes(), "folder/e\u{301}"),
    ] {
        let root = TestRoot::created("refused-name");
        let folder = root.0.join("folder");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join(std::ffi::OsStr::from_bytes(name)), b"content").unwrap();
        let error = CheckoutReader::open(&root.0, None)
            .unwrap()
            .capture_streaming(limits(), &BTreeSet::new(), &mut |_| Ok(()), &mut || Ok(()))
            .unwrap_err();
        assert!(error.to_string().contains(shown), "{error}");
    }
}

#[test]
fn a_capture_names_each_file_by_its_content_and_keeps_tracked_ignored_paths() {
    let root = TestRoot::created("scan");
    fs::write(root.0.join(".layrsignore"), b"ignored\n").unwrap();
    fs::write(root.0.join("ignored"), b"tracked").unwrap();
    fs::write(root.0.join("binary"), [0, 255, 1]).unwrap();
    fs::write(root.0.join("empty"), []).unwrap();
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let tracked = BTreeSet::from(["ignored".into()]);
    let (projection, manifests) = reader
        .capture_streaming(limits(), &tracked, &mut |_| Ok(()), &mut || Ok(()))
        .unwrap();
    assert_eq!(
        projection,
        projected(&root.0, &[".layrsignore", "binary", "empty", "ignored"])
    );
    let entries = projection.iter().map(|entry| {
        let CheckoutProjectionContent::File { file_id, .. } = &entry.content else {
            panic!("{entry:?}");
        };
        TreeEntry::new(
            RepoPathComponent::parse(&entry.path).unwrap(),
            TreeEntryTarget::file(file_id.clone()),
            false,
        )
    });
    assert_eq!(
        projection_tree_id(&projection).unwrap(),
        *Tree::new(entries.collect()).unwrap().id()
    );
    assert!(manifests.iter().any(|m| m.byte_length() == 0));
}
/// Files hashed on a second thread, at the root and in parallel subtrees, get
/// the ids of their content like the shorter ones; a failing observer still
/// ends the capture.
#[test]
fn files_around_the_second_hash_thread_length_get_the_ids_of_their_content() {
    let root = TestRoot::created("scan");
    let beside = 4 * 1024 * 1024;
    let mut expected = BTreeMap::new();
    for (folder, step) in [("", 1), ("a/", 3), ("b/", 5)] {
        fs::create_dir_all(root.0.join(folder)).unwrap();
        for length in [beside - 1, beside, beside + 1, 2 * beside + 7] {
            let bytes: Vec<u8> = (0..length).map(|n| (n * step % 251) as u8).collect();
            let path = format!("{folder}{length}.bin");
            fs::write(root.0.join(&path), &bytes).unwrap();
            expected.insert(path, layrs_core::scm::FileId::from_bytes(&bytes));
        }
    }
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let bounds = CheckoutLimits {
        max_file_bytes: 16 * 1024 * 1024,
        max_total_bytes: 128 * 1024 * 1024,
        ..limits()
    };
    let mut chunks = BTreeMap::new();
    let (projection, manifests) = reader
        .capture_streaming(
            bounds,
            &BTreeSet::new(),
            &mut |chunk| {
                chunks.insert(chunk.id().clone(), chunk.bytes().to_vec());
                Ok(())
            },
            &mut || Ok(()),
        )
        .unwrap();
    let ids: BTreeMap<_, _> = projection
        .into_iter()
        .map(|entry| match entry.content {
            CheckoutProjectionContent::File { file_id, .. } => (entry.path, file_id),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(ids, expected);
    assert_eq!(manifests.len(), expected.len());
    for manifest in manifests {
        manifest
            .verify_chunks(|id| chunks.get(id).cloned())
            .unwrap();
    }
    let error = reader
        .capture_streaming(
            bounds,
            &BTreeSet::new(),
            &mut |_| Err(io::Error::other("observer")),
            &mut || Ok(()),
        )
        .unwrap_err();
    assert_eq!(error.to_string(), "observer");
}
/// Several root subdirectories are walked as parallel subtrees: the result
/// holds every file in path order, every subtree's chunks reach the observer,
/// and the entry limit holds across all of them.
#[test]
fn parallel_subtrees_capture_every_file_in_order_and_share_the_limits() {
    let root = TestRoot::created("scan");
    fs::write(root.0.join("top.txt"), b"top").unwrap();
    for directory in 0..6 {
        let path = root.0.join(format!("d{directory}/nested"));
        fs::create_dir_all(&path).unwrap();
        for file in 0..5 {
            fs::write(
                root.0.join(format!("d{directory}/f{file}.txt")),
                format!("{directory}:{file}"),
            )
            .unwrap();
        }
        fs::write(path.join("deep.txt"), format!("deep {directory}")).unwrap();
    }
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let mut chunks = 0;
    let (projection, manifests) = reader
        .capture_streaming(
            limits(),
            &BTreeSet::new(),
            &mut |_| {
                chunks += 1;
                Ok(())
            },
            &mut || Ok(()),
        )
        .unwrap();
    let mut paths = vec!["top.txt".to_owned()];
    for directory in 0..6 {
        paths.extend((0..5).map(|file| format!("d{directory}/f{file}.txt")));
        paths.push(format!("d{directory}/nested/deep.txt"));
    }
    paths.sort();
    assert_eq!(projection, projected(&root.0, &paths));
    assert_eq!(manifests.len(), 37);
    assert!(chunks >= 37);
    // 1 file + 6 directories + 6 * (5 files + 1 directory + 1 file) entries.
    let mut bounds = limits();
    bounds.max_entries = 1 + 6 + 6 * 7 - 1;
    let error = reader
        .capture_streaming(bounds, &BTreeSet::new(), &mut |_| Ok(()), &mut || Ok(()))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    bounds.max_entries += 1;
    assert!(
        reader
            .capture_streaming(bounds, &BTreeSet::new(), &mut |_| Ok(()), &mut || Ok(()))
            .is_ok()
    );
    // A file the trust hook vouches for is not opened; the others are.
    let vouched = |path: &str, listed: &fs::Metadata| {
        path.ends_with("f0.txt").then(|| TrustedFile {
            file_id: layrs_core::scm::FileId::from_bytes(b"vouched"),
            length: listed.len(),
            executable: false,
        })
    };
    let observed = reader
        .observe_streaming_trusting(limits(), &BTreeSet::new(), None, &vouched)
        .unwrap();
    assert_eq!(observed.trusted, 6);
    assert_eq!(observed.hashed.len(), 37 - 6);
    assert_eq!(observed.entries.len(), 37);
    // A subtree that cannot be represented fails the whole walk.
    fs::write(root.0.join("d3/cafe\u{301}.txt"), b"x").unwrap();
    assert!(
        reader
            .capture_streaming(limits(), &BTreeSet::new(), &mut |_| Ok(()), &mut || Ok(()))
            .is_err()
    );
}
