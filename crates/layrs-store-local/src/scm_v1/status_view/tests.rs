use super::*;
use crate::scm_v1::checkout::{CheckoutProjectionContent, CheckoutProjectionEntry};
use layrs_core::scm::FileId;
use std::sync::Mutex;

fn file(path: &str, length: u64) -> CheckoutProjectionEntry {
    CheckoutProjectionEntry {
        path: path.into(),
        content: CheckoutProjectionContent::File {
            file_id: FileId::from_bytes(path.as_bytes()),
            byte_length: length,
            executable: false,
        },
    }
}

fn stat(length: u64, modified: i64) -> StatKey {
    StatKey {
        length,
        modified,
        created: Some(modified - 5),
        inode: None,
        changed: None,
        mode: Some(0),
    }
}

/// A file that changes its length while it is read has no content to compare, and
/// one byte more than expected is enough to know.
#[test]
fn only_a_file_of_the_expected_length_is_hashed() {
    let bytes = vec![7; 64 * 1024 + 1];
    let hash = |length| {
        let mut left = bytes.as_slice();
        let content = compare::hash_exactly(&mut left, length as u64).unwrap();
        (content, bytes.len() - left.len())
    };
    let length = bytes.len();
    assert_eq!(hash(length), (Some(FileId::from_bytes(&bytes)), length));
    assert_eq!(hash(length + 1), (None, length));
    assert_eq!(hash(10), (None, 11));
}

/// Folders are entries too: a deep tree of few files holds many times more
/// entries than files, and still takes no more threads.
#[test]
fn a_deep_tree_is_encoded_on_as_few_threads_as_a_flat_one() {
    let projection: Vec<_> = (0..10_000)
        .map(|n| file(&format!("d{n:05}/a/b/c/d/e/f/g/h/i/j/k/file"), 1))
        .collect();
    let threads = Mutex::new(std::collections::HashSet::new());
    encode_sections(&projection, 100, &|_, _| {
        let thread = std::thread::current().id();
        threads.lock().unwrap().insert(thread);
        Proof::None
    });
    assert!(threads.into_inner().unwrap().len() <= 8);
}

#[test]
fn sections_round_trip_with_folders_and_proofs() {
    let projection = vec![
        file("a-b.txt", 3),
        file("a/b/c.txt", 4),
        file("a/b/d.txt", 5),
        file("a/x.txt", 6),
        CheckoutProjectionEntry {
            path: "link".into(),
            content: CheckoutProjectionContent::Symlink {
                target: "a/x.txt".into(),
            },
        },
        file("z.txt", 7),
    ];
    let sections = encode_sections(&projection, 100, &|position, _| match projection[position]
        .path
        .as_str()
    {
        "a/b/c.txt" => Proof::Base(stat(4, 1_000), 9_000),
        "a/x.txt" => Proof::Other(stat(6, 2_000), 9_500),
        _ => Proof::None,
    });
    let bytes = encode("blake3:tree", Some("step:one"), 100, &sections);
    let view = StatusView::parse(bytes).unwrap();
    assert_eq!(view.tree(), "blake3:tree");
    assert_eq!(view.step(), Some("step:one"));
    let names = |folder: &str| {
        let mut cursor = view.folder(folder).unwrap();
        let mut out = Vec::new();
        while let Some((name, entry)) = cursor.next() {
            out.push(format!("{name}:{entry:?}"));
        }
        out
    };
    assert_eq!(
        names(""),
        vec![
            "a:Folder".to_owned(),
            format!(
                "a-b.txt:File(BaseFile {{ length: 3, executable: false, proof: None, digest: Some({:?}) }})",
                FileId::from_bytes(b"a-b.txt").digest_bytes()
            ),
            "link:Symlink(\"a/x.txt\")".to_owned(),
            format!(
                "z.txt:File(BaseFile {{ length: 7, executable: false, proof: None, digest: Some({:?}) }})",
                FileId::from_bytes(b"z.txt").digest_bytes()
            ),
        ]
    );
    assert_eq!(names("a")[0], "b:Folder");
    assert!(names("a/b")[0].contains("Base(StatKey { length: 4, modified: 1000"));
    assert!(names("a")[1].contains("Other("));
    // Truncated or extended bytes are refused.
    let full = encode("t", None, 0, &sections);
    assert!(StatusView::parse(full[..full.len() - 1].to_vec()).is_none());
    let mut longer = full.clone();
    longer.push(0);
    assert!(StatusView::parse(longer).is_none());
    // Any damaged byte is a miss, not another proof.
    let middle = full.len() / 2;
    let mut damaged = full.clone();
    damaged[middle] ^= 1;
    assert!(StatusView::parse(damaged).is_none());
    assert!(StatusView::parse(full).unwrap().step().is_none());
}

/// The full comparison refuses such a name: `status` leaves it the answer.
#[cfg(windows)]
#[test]
fn a_new_file_whose_name_windows_reserves_is_left_to_the_full_path() {
    let root = std::env::temp_dir().join(format!("layrs-status-name-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    // A canonical path is verbatim: the name keeps its last dot.
    let root = std::fs::canonicalize(&root).unwrap();
    let sections = encode_sections(&[], 0, &|_, _| Proof::None);
    let view = StatusView::parse(encode("t", None, 0, &sections)).unwrap();
    let verdict = |name: &str| {
        std::fs::write(root.join(name), b"new").unwrap();
        let verdict = view.verdict(&CheckoutReader::open(&root, None).unwrap());
        std::fs::remove_file(root.join(name)).unwrap();
        verdict.unwrap()
    };
    assert_eq!(verdict("plain"), Verdict::Changed);
    assert_eq!(verdict("dotted."), Verdict::Unknown);
    std::fs::remove_dir_all(root).unwrap();
}
