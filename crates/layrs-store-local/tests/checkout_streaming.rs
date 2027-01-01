use layrs_core::scm::{FileId, RepoPathComponent, Tree, TreeEntry, TreeEntryTarget};
use layrs_store_local::scm_v1::{change_index::StatKey, checkout::*};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::Path,
};

mod common;
use common::TestRoot;

/// What two equal passes over the folder of `reader` find.
fn capture(
    reader: &CheckoutReader,
    tracked: &dyn Tracked,
    observe: &mut Observe<'_>,
) -> io::Result<Vec<CheckoutProjectionEntry>> {
    let captured = reader.capture_streaming(tracked, None, None, Passes::Equal, observe)?;
    Ok(captured.entries)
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
fn streaming_scan_rejects_continuous_changes_and_names_the_file() {
    let root = TestRoot::created("scan");
    let path = root.0.join("changing.bin");
    fs::write(&path, vec![3; 2 * 1024 * 1024]).unwrap();
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let mut calls = 0;
    let error = capture(&reader, &BTreeSet::new(), &mut |_| {
        calls += 1;
        let mut file = fs::OpenOptions::new().append(true).open(&path)?;
        file.write_all(b"changed")?;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert!(error.to_string().contains("changing.bin"), "{error}");
    assert!(calls >= 3);
}

/// Deletes a link of the folder once it is listed.
#[cfg(unix)]
struct DeletesLink<'a>(&'a Path);
#[cfg(unix)]
impl Tracked for DeletesLink<'_> {
    fn contains(&self, path: &str) -> bool {
        if path == "link" {
            fs::remove_file(self.0.join(path)).unwrap();
        }
        false
    }
    fn holds_below(&self, _: &str) -> bool {
        false
    }
}

/// What is deleted between its listing and its reading only costs another pass.
#[cfg(unix)]
#[test]
fn a_link_deleted_during_a_capture_is_left_out_of_it() {
    let root = TestRoot::created("deleted-link");
    fs::write(root.0.join("a"), b"kept").unwrap();
    std::os::unix::fs::symlink("a", root.0.join("link")).unwrap();
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let entries = capture(&reader, &DeletesLink(&root.0), &mut |_| Ok(())).unwrap();
    assert_eq!(entries, projected(&root.0, &["a"]));
}

/// One name among thousands is found from the refusal.
#[cfg(unix)]
#[test]
fn a_refused_capture_names_the_entry() {
    use std::os::unix::ffi::OsStrExt;
    for (name, shown) in [
        (&b"bad\xff"[..], "folder: a name is not UTF-8: bad\u{fffd}"),
        ("e\u{301}".as_bytes(), "folder/e\u{301}"),
    ] {
        let root = TestRoot::created("refused-name");
        let folder = root.0.join("folder");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join(std::ffi::OsStr::from_bytes(name)), b"content").unwrap();
        let reader = CheckoutReader::open(&root.0, None).unwrap();
        let error = capture(&reader, &BTreeSet::new(), &mut |_| Ok(())).unwrap_err();
        assert!(error.to_string().contains(shown), "{error}");
    }
}

/// Once, and by its path in the checkout.
#[cfg(unix)]
#[test]
fn an_unreadable_folder_and_what_is_in_the_way_of_a_restore_are_named() {
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
    let root = TestRoot::created("unreadable");
    let folder = root.0.join("a/folder");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(std::ffi::OsStr::from_bytes(b"bad\xff")), b"").unwrap();
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let target = CheckoutProjectionEntry {
        path: "a/folder".into(),
        content: CheckoutProjectionContent::Symlink { target: "x".into() },
    };
    let error = reader.untracked_obstructions(&BTreeSet::new(), &[target]);
    let expected = "a/folder: a name is not UTF-8: bad\u{fffd}";
    assert_eq!(error.unwrap_err().to_string(), expected);

    fs::set_permissions(&folder, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&folder).is_ok() {
        eprintln!("not checked: this user reads every folder");
        return;
    }
    let error = capture(&reader, &BTreeSet::new(), &mut |_| Ok(()));
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
    let expected = format!("a/folder: {}", io::Error::from_raw_os_error(libc::EACCES));
    assert_eq!(error.unwrap_err().to_string(), expected);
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
    let mut manifests = Vec::new();
    let projection = capture(&reader, &tracked, &mut |read| {
        if let ReadContent::File(manifest, _) = read {
            manifests.push(manifest);
        }
        Ok(())
    })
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
/// the ids of their content like the shorter ones, those whose chunks come one
/// by one too; a failing observer still ends the capture.
#[test]
fn files_around_the_second_hash_thread_length_get_the_ids_of_their_content() {
    let root = TestRoot::created("scan");
    let beside = 4 * 1024 * 1024;
    let mut expected = BTreeMap::new();
    for (folder, step) in [("", 1), ("a/", 3), ("b/", 5)] {
        fs::create_dir_all(root.0.join(folder)).unwrap();
        for length in [beside - 1, beside, beside + 1, 4 * beside + 7] {
            let bytes: Vec<u8> = (0..length).map(|n| (n * step % 251) as u8).collect();
            let path = format!("{folder}{length}.bin");
            fs::write(root.0.join(&path), &bytes).unwrap();
            expected.insert(path, layrs_core::scm::FileId::from_bytes(&bytes));
        }
    }
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let (mut chunks, mut manifests) = (BTreeMap::new(), BTreeMap::new());
    let projection = capture(&reader, &BTreeSet::new(), &mut |read| {
        match read {
            ReadContent::Chunk(chunk) => {
                chunks.insert(chunk.id().clone(), chunk.bytes().to_vec());
            }
            ReadContent::File(manifest, only) => {
                assert!(only.is_none());
                let named = manifest.chunks().iter().map(|chunk| chunk.chunk_id());
                assert!(named.into_iter().all(|id| chunks.contains_key(id)));
                manifests.insert(manifest.file_id().clone(), manifest);
            }
        }
        Ok(())
    })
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
    for manifest in manifests.into_values() {
        manifest
            .verify_chunks(|id| chunks.get(id).cloned())
            .unwrap();
    }
    let error = capture(&reader, &BTreeSet::new(), &mut |_| {
        Err(io::Error::other("observer"))
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "observer");
}
/// More folders than are kept open, below one that is: each file is read in its
/// own folder.
#[test]
fn files_of_one_name_are_read_each_in_its_folder() {
    let root = TestRoot::created("same-names");
    let mut paths = vec!["top/same".to_owned()];
    paths.extend((0..40).map(|folder| format!("top/{folder:02}/same")));
    paths.sort();
    for path in &paths {
        let disk = root.0.join(path);
        fs::create_dir_all(disk.parent().unwrap()).unwrap();
        fs::write(disk, path).unwrap();
    }
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let projection = capture(&reader, &BTreeSet::new(), &mut |_| Ok(())).unwrap();
    assert_eq!(projection, projected(&root.0, &paths));
}

/// Several root subdirectories are walked as parallel subtrees: the result
/// holds every file in path order, every subtree's contents reach the observer,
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
    let mut files = 0;
    let projection = capture(&reader, &BTreeSet::new(), &mut |read| {
        let ReadContent::File(manifest, Some(chunk)) = read else {
            panic!("a small file comes at once");
        };
        assert_eq!(manifest.chunks()[0].chunk_id(), chunk.id());
        files += 1;
        Ok(())
    })
    .unwrap();
    let mut paths = vec!["top.txt".to_owned()];
    for directory in 0..6 {
        paths.extend((0..5).map(|file| format!("d{directory}/f{file}.txt")));
        paths.push(format!("d{directory}/nested/deep.txt"));
    }
    paths.sort();
    assert_eq!(projection, projected(&root.0, &paths));
    // Two equal passes.
    assert_eq!(files, 2 * 37);
    // 1 file + 6 directories + 6 * (5 files + 1 directory + 1 file) entries.
    let entries = 1 + 6 + 6 * 7;
    let reader = reader.with_max_entries(entries - 1);
    let error = capture(&reader, &BTreeSet::new(), &mut |_| Ok(())).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    let reader = reader.with_max_entries(entries);
    assert!(capture(&reader, &BTreeSet::new(), &mut |_| Ok(())).is_ok());
    // A file the trust hook vouches for is not opened; the others are.
    let vouched = |path: &str, listed: &fs::Metadata| {
        path.ends_with("f0.txt").then(|| TrustedFile {
            file_id: layrs_core::scm::FileId::from_bytes(b"vouched"),
            length: listed.len(),
            executable: false,
        })
    };
    let observed = reader
        .observe(&BTreeSet::new(), None, Some(&vouched), Passes::Single)
        .unwrap();
    assert_eq!(observed.trusted, 6);
    assert_eq!(observed.hashed.len(), 37 - 6);
    assert_eq!(observed.entries.len(), 37);
    // A subtree that cannot be represented fails the whole walk.
    fs::write(root.0.join("d3/cafe\u{301}.txt"), b"x").unwrap();
    assert!(capture(&reader, &BTreeSet::new(), &mut |_| Ok(())).is_err());
}

/// Refused by its name before any file is read, whatever stands there.
#[test]
fn a_path_too_deep_is_refused_by_its_name() {
    let root = TestRoot::created("too-deep");
    let folder = |depth| vec!["d"; depth].join("/");
    fs::create_dir_all(root.0.join(folder(128))).unwrap();
    fs::write(root.0.join(folder(127)).join("last"), b"kept").unwrap();
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let mut read = 0;
    let mut count = |_| {
        read += 1;
        Ok(())
    };
    let entries = capture(&reader, &BTreeSet::new(), &mut count).unwrap();
    assert_eq!(entries, projected(&root.0, &[folder(127) + "/last"]));
    read = 0;
    let deeper = folder(128) + "/deeper";
    fs::write(root.0.join(&deeper), b"refused").unwrap();
    let mut count = |_| {
        read += 1;
        Ok(())
    };
    let error = capture(&reader, &BTreeSet::new(), &mut count).unwrap_err();
    assert!(error.to_string().starts_with(&deeper), "{error}");
    assert_eq!(read, 0);
}

#[test]
fn a_folder_with_too_many_names_is_refused_by_its_name() {
    let link = |path| CheckoutProjectionEntry {
        path,
        content: CheckoutProjectionContent::Symlink { target: "x".into() },
    };
    for (folder, shown) in [("", "."), ("a/b/", "a/b")] {
        let entries = (0..262_145).map(|n| link(format!("{folder}{n:06}")));
        let entries = entries.collect::<Vec<_>>();
        let error = projection_tree_id(&entries).unwrap_err().to_string();
        let expected = format!("{shown}: more than 262144 names in one folder");
        assert_eq!(error, expected);
        projection_tree_id(&entries[1..]).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn a_folder_with_too_many_names_is_refused_before_its_files_are_read() {
    let root = TestRoot::created("wide");
    fs::write(root.0.join("file"), "read").unwrap();
    for name in 0..262_144 {
        std::os::unix::fs::symlink("x", root.0.join(format!("{name:06}"))).unwrap();
    }
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let mut read = 0;
    let mut count = |_| {
        read += 1;
        Ok(())
    };
    let error = capture(&reader, &BTreeSet::new(), &mut count).unwrap_err();
    assert!(error.to_string().contains("names in one folder"), "{error}");
    assert_eq!(read, 0);
}

/// What stands where a file was observed is refused, not waited for.
#[cfg(unix)]
#[test]
fn an_observed_file_is_read_again_only_as_it_was() {
    let root = TestRoot::created("read-again");
    let path = root.0.join("file");
    fs::write(&path, b"content").unwrap();
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let observed = projected(&root.0, &["file"]);
    let read = reader.read_observed(&observed).unwrap();
    let CheckoutContent::File { bytes, .. } = &read[0].content else {
        panic!("{read:?}");
    };
    assert_eq!(bytes, b"content");
    let changed = || {
        let error = reader.read_observed(&observed).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock, "{error}");
    };
    fs::write(&path, b"changed").unwrap();
    changed();
    fs::remove_file(&path).unwrap();
    changed();
    let made = std::process::Command::new("mkfifo").arg(&path).status();
    assert!(made.unwrap().success());
    changed();
    fs::remove_file(&path).unwrap();
    fs::write(root.0.join("other"), b"content").unwrap();
    std::os::unix::fs::symlink("other", &path).unwrap();
    changed();
}

/// Another process may hold a lease on a file, as a Samba server does: it is
/// asked for the file, and waited for.
#[cfg(target_os = "linux")]
#[test]
fn a_leased_file_is_waited_for() {
    use std::os::fd::AsRawFd;
    /// The signal that asks for a leased file, ignored until this is dropped.
    struct Ignored(libc::sighandler_t);
    impl Drop for Ignored {
        fn drop(&mut self) {
            // SAFETY: what `signal` answered.
            unsafe { libc::signal(libc::SIGIO, self.0) };
        }
    }
    // SAFETY: only this test asks for that signal, with its lease.
    let _ignored = Ignored(unsafe { libc::signal(libc::SIGIO, libc::SIG_IGN) });
    let root = TestRoot::created("leased");
    let path = root.0.join("file");
    fs::write(&path, b"content").unwrap();
    let held = fs::File::options().write(true).open(&path).unwrap();
    // SAFETY: a live descriptor, and commands that take an integer.
    let control = |command, value: i32| unsafe { libc::fcntl(held.as_raw_fd(), command, value) };
    if control(libc::F_SETLEASE, libc::F_WRLCK) != 0 {
        eprintln!("not checked: this system gives no lease");
        return;
    }
    let expected = {
        let content = CheckoutProjectionContent::File {
            file_id: FileId::from_bytes(b"content"),
            byte_length: 7,
            executable: false,
        };
        vec![CheckoutProjectionEntry {
            path: "file".into(),
            content,
        }]
    };
    let entries = std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            let reader = CheckoutReader::open(&root.0, None).unwrap();
            capture(&reader, &BTreeSet::new(), &mut |_| Ok(()))
        });
        while control(libc::F_GETLEASE, 0) == libc::F_WRLCK && !read.is_finished() {
            std::thread::yield_now();
        }
        control(libc::F_SETLEASE, libc::F_UNLCK);
        read.join().unwrap()
    });
    assert_eq!(entries.unwrap(), expected);
}

/// Between its listing and its reading, a file is replaced.
#[test]
fn a_capture_describes_the_file_that_it_read() {
    let root = TestRoot::created("replaced");
    fs::write(root.0.join("file"), b"listed").unwrap();
    let reader = CheckoutReader::open(&root.0, None).unwrap();
    let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let replace = |path: &str, _: &fs::Metadata| {
        let mut file = fs::File::create(root.0.join(path)).unwrap();
        file.write_all(b"edited").unwrap();
        file.set_modified(long_ago).unwrap();
        None
    };
    let nothing = BTreeSet::new();
    let found = reader
        .observe(&nothing, None, Some(&replace), Passes::Single)
        .unwrap();
    assert_eq!(found.entries, projected(&root.0, &["file"]));
    let read = fs::metadata(root.0.join("file")).unwrap();
    assert_eq!(found.hashed[0].1, StatKey::of(&read));
}

/// Two projects, one inside the other: the outer one never answers for what moves.
#[cfg(unix)]
#[test]
fn a_folder_that_moved_has_no_holder() {
    let root = TestRoot::created("holder");
    let root = fs::canonicalize(root.path()).unwrap();
    for folder in [
        ".layrs",
        "plain",
        "inner/.layrs",
        "inner/deep",
        "inner/one/two",
    ] {
        fs::create_dir_all(root.join(folder)).unwrap();
    }
    let found = |opened: CheckoutReader, file: Option<&str>| {
        let holder = opened.holder(file.map(|file| file.as_ref()))?.unwrap();
        let at = holder.root().to_path_buf();
        holder.confirm(&at, None).map(|()| at)
    };
    for (given, from, to) in [
        ("inner", "inner", "away"),
        ("inner/one/two", "inner", "away"),
        ("inner/one/two", "inner/one", "inner/deep/one"),
        ("inner/one/two", "inner/one", "plain/one"),
        ("inner/one/two", "inner/one/two", "inner/deep/two"),
        ("inner/one/two", "inner/one/two", "inner/two"),
        ("inner/one/two", "inner/one/two", "plain/two"),
    ] {
        let open = || CheckoutReader::open(root.join(given), None).unwrap();
        let opened = open();
        let (from, to) = (root.join(from), root.join(to));
        fs::rename(&from, &to).unwrap();
        assert!(found(opened, None).is_err(), "{given}: {from:?} to {to:?}");
        fs::rename(&to, &from).unwrap();
        assert_eq!(found(open(), None).unwrap(), root.join("inner"));
    }
    let open = || CheckoutReader::open(root.join("inner"), None).unwrap();
    for file in ["gone", "../plain"] {
        assert!(found(open(), Some(file)).is_err(), "{file} is not in it");
    }
    let opened = open();
    fs::rename(root.join("inner"), root.join("away")).unwrap();
    fs::create_dir_all(root.join("inner/.layrs")).unwrap();
    assert!(found(opened, None).is_err(), "another project at its place");
}

/// A folder is looked for from the one below it, never by a whole path.
#[test]
#[cfg(target_os = "linux")]
fn a_folder_has_a_holder_however_long_its_path_is() {
    let root = TestRoot::created("far-below");
    let root = fs::canonicalize(root.path()).unwrap();
    // Two halves, put one below the other: no call takes the whole path.
    let half = ["long".repeat(50).as_str(); 12].join("/");
    for name in ["above", "below"] {
        fs::create_dir_all(root.join(name).join(&half)).unwrap();
    }
    fs::create_dir(root.join("above/.layrs")).unwrap();
    let far = root.join("above").join(&half).join("below");
    fs::rename(root.join("below"), &far).unwrap();
    let opened = CheckoutReader::open(far.join(&half), None).unwrap();
    let holder = opened.holder(None).unwrap().unwrap();
    assert_eq!(holder.root(), root.join("above"));
}
