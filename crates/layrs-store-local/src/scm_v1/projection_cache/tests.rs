use super::*;
use layrs_core::scm::FileId;
use std::fs;

fn entries() -> Vec<CheckoutProjectionEntry> {
    let file = |path: &str, data: &[u8]| CheckoutProjectionEntry {
        path: path.into(),
        content: CheckoutProjectionContent::File {
            file_id: FileId::from_bytes(data),
            byte_length: data.len() as u64,
            executable: false,
        },
    };
    vec![
        file("a.txt", b"a"),
        file("d/b.txt", b"bb"),
        CheckoutProjectionEntry {
            path: "d/link".into(),
            content: CheckoutProjectionContent::Symlink {
                target: "b.txt".into(),
            },
        },
        file("d/sub/c.txt", b"ccc"),
        CheckoutProjectionEntry {
            path: "d/sub/run.sh".into(),
            content: CheckoutProjectionContent::File {
                file_id: FileId::from_bytes(&[7; 300]),
                byte_length: 300,
                executable: true,
            },
        },
    ]
}

fn stored(cache: &Projections, root: &str) -> Option<Vec<u8>> {
    cache.fetch(root, MAX_BYTES).ok().flatten()
}

/// A value large enough to be read and checked on several threads
/// reads back exactly; a leaf used as a folder far from the first slice
/// is still found.
#[test]
fn a_large_projection_reads_back_on_several_threads() {
    let root = std::env::temp_dir().join(format!(
        "layrs-projection-cache-large-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let mut large: Vec<CheckoutProjectionEntry> = (0..40_000)
        .map(|i| CheckoutProjectionEntry {
            path: format!("d{}/f{i:05}.txt", i % 7),
            content: CheckoutProjectionContent::File {
                file_id: FileId::from_bytes(format!("{i}").as_bytes()),
                byte_length: i as u64,
                executable: i % 11 == 0,
            },
        })
        .collect();
    large.sort_by(|a, b| a.path.cmp(&b.path));
    let tree = TreeId::parse(format!("blake3:{}", blake3::hash(b"large"))).unwrap();
    save(&root, &tree, &tree, &large, None);
    assert_eq!(load(&root, &tree, None), Some(large.clone()));
    assert!(well_formed(&large));
    // `d6/f39999.txt` as a file and as a folder, in the last slice.
    let mut malformed = large.clone();
    let last = malformed.last().unwrap().clone();
    malformed.push(CheckoutProjectionEntry {
        path: format!("{}/inner", last.path),
        ..last
    });
    assert!(!well_formed(&malformed));
    // Out of order across slices.
    let mut unsorted = large;
    unsorted.swap(0, 30_000);
    assert!(!well_formed(&unsorted));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn roundtrip_binding_and_corruption_fall_back_to_none() {
    let root = std::env::temp_dir().join(format!("layrs-projection-cache-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let tree = TreeId::parse(format!("blake3:{}", blake3::hash(b"tree"))).unwrap();
    save(&root, &tree, &tree, &entries(), None);
    assert_eq!(load(&root, &tree, None), Some(entries()));
    // Another Tree never reads this value as its own, even copied.
    let other = TreeId::parse(format!("blake3:{}", blake3::hash(b"other"))).unwrap();
    let cache = Projections::open(&root, Access::Write).unwrap();
    let bytes = stored(&cache, tree.as_str()).unwrap();
    cache.insert(other.as_str(), None, false, &bytes).unwrap();
    assert_eq!(load(&root, &other, None), None);
    // Any flipped byte fails the checksum, and the value is removed.
    let mut damaged = bytes.clone();
    let middle = damaged.len() / 2;
    damaged[middle] ^= 1;
    cache.insert(tree.as_str(), None, false, &damaged).unwrap();
    assert_eq!(load(&root, &tree, None), None);
    assert!(stored(&cache, tree.as_str()).is_none());
    save(&root, &tree, &tree, &entries(), None);
    remove(&root, &tree);
    assert!(stored(&cache, tree.as_str()).is_none());
    drop(cache);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn only_the_most_recent_projections_are_kept() {
    let root = std::env::temp_dir().join(format!(
        "layrs-projection-cache-prune-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let trees: Vec<TreeId> = (0..KEPT + 4)
        .map(|n| TreeId::parse(format!("blake3:{}", blake3::hash(&[n as u8]))).unwrap())
        .collect();
    for tree in &trees {
        save(&root, tree, tree, &entries(), None);
    }
    assert!(Projections::open(&root, Access::Write).unwrap().count() <= KEPT);
    assert_eq!(load(&root, trees.last().unwrap(), None), Some(entries()));
    let _ = fs::remove_dir_all(&root);
}

fn many(count: usize, seed: u8) -> Vec<CheckoutProjectionEntry> {
    (0..count)
        .map(|n| {
            (
                format!("d{}/f{n:05}.txt", n % 7),
                CheckoutProjectionContent::File {
                    file_id: FileId::from_bytes(&[seed, n as u8, (n >> 8) as u8]),
                    byte_length: n as u64,
                    executable: false,
                },
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>()
        .into_iter()
        .map(|(path, content)| CheckoutProjectionEntry { path, content })
        .collect::<Vec<_>>()
}

#[test]
fn close_projections_are_deltas_bound_to_their_exact_base() {
    let root = std::env::temp_dir().join(format!(
        "layrs-projection-cache-delta-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let tree = |n: u8| TreeId::parse(format!("blake3:{}", blake3::hash(&[n, 99]))).unwrap();
    let base = many(400, 1);
    save(&root, &tree(0), &tree(0), &base, None);
    // A few paths changed, one removed, one added: a delta, much smaller.
    let mut next = base.clone();
    next.remove(3);
    next[10].content = CheckoutProjectionContent::Symlink {
        target: "elsewhere".into(),
    };
    next.push(CheckoutProjectionEntry {
        path: "zz/new.txt".into(),
        content: CheckoutProjectionContent::File {
            file_id: FileId::from_bytes(b"new"),
            byte_length: 3,
            executable: true,
        },
    });
    save(&root, &tree(1), &tree(1), &next, None);
    let cache = Projections::open(&root, Access::Write).unwrap();
    let size = |n: u8| stored(&cache, tree(n).as_str()).unwrap().len();
    assert!(size(1) * 20 < size(0), "{} vs {}", size(1), size(0));
    assert_eq!(load(&root, &tree(1), None), Some(next.clone()));
    assert_eq!(load(&root, &tree(0), None), Some(base.clone()));
    // Most paths changed: a complete projection.
    let far = many(400, 2);
    save(&root, &tree(2), &tree(2), &far, None);
    assert!(
        cache
            .rows()
            .iter()
            .any(|row| row.root == tree(2).as_str() && row.base.is_none())
    );
    assert_eq!(load(&root, &tree(2), None), Some(far));
    // A delta never applies to other bytes than its base's: a base
    // rewritten (same Tree, other bytes) leaves it unreadable and removed.
    let mut altered = base.clone();
    altered.truncate(399);
    cache.remove(tree(0).as_str());
    save(&root, &tree(0), &tree(0), &altered, None);
    assert_eq!(load(&root, &tree(1), None), None);
    assert!(stored(&cache, tree(1).as_str()).is_none());
    drop(cache);
    let _ = fs::remove_dir_all(&root);
}

/// Against a trim running beside other writers: a delta is written only
/// while its base is recorded, a complete projection a recorded delta
/// applies to is never removed, a value touched since the trim read it
/// stays, and a sequence is never reused after the newest value goes.
#[test]
fn a_trim_and_concurrent_writers_keep_every_delta_its_base() {
    let root = std::env::temp_dir().join(format!(
        "layrs-projection-cache-trim-race-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let cache = Projections::open(&root, Access::Create).unwrap();
    let seq_of = |root: &str| {
        cache
            .rows()
            .into_iter()
            .find(|row| row.root == root)
            .map(|row| row.seq)
    };
    assert!(
        !cache
            .insert("delta", Some(("base", 1)), false, b"d")
            .unwrap()
    );
    assert!(seq_of("delta").is_none());
    assert!(cache.insert("base", None, false, b"b").unwrap());
    let base_seq = seq_of("base").unwrap();
    // Bound to the base as read: not once it changed.
    assert!(
        !cache
            .insert("delta", Some(("base", base_seq + 1)), false, b"d")
            .unwrap()
    );
    assert!(
        cache
            .insert("delta", Some(("base", base_seq)), false, b"d")
            .unwrap()
    );
    assert!(!cache.remove_unused("base", base_seq));
    assert!(cache.remove_unused("delta", seq_of("delta").unwrap()));
    assert!(cache.touch("base"));
    assert!(!cache.remove_unused("base", base_seq));
    let newest = seq_of("base").unwrap();
    assert_eq!(cache.newest_seq(), Some(newest));
    assert!(cache.remove_unused("base", newest));
    // The clock keeps going once the newest row went, at once.
    assert!(cache.insert("next", None, false, b"n").unwrap());
    assert!(seq_of("next").unwrap() > newest);
    // A delta never bases on itself, nor replaces a projection another
    // delta applies to.
    let next = seq_of("next").unwrap();
    assert!(
        !cache
            .insert("next", Some(("next", next)), false, b"self")
            .unwrap()
    );
    assert!(
        cache
            .insert("on-next", Some(("next", next)), false, b"x")
            .unwrap()
    );
    assert!(cache.insert("other", None, false, b"o").unwrap());
    let other = seq_of("other").unwrap();
    assert!(
        !cache
            .insert("next", Some(("other", other)), false, b"d")
            .unwrap()
    );
    // Removed only while as read and no delta applies to it.
    assert!(!cache.remove_unused("next", next));
    assert!(cache.remove("on-next"));
    assert!(cache.remove_unused("next", next));
    drop(cache);
    let _ = fs::remove_dir_all(&root);
}

/// Two writers on their own connections: each sequence is given and applied
/// in one write transaction, so every row has its own and the clock holds
/// the newest.
#[test]
fn concurrent_writers_take_distinct_sequences() {
    let root = std::env::temp_dir().join(format!(
        "layrs-projection-cache-clock-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    drop(Projections::open(&root, Access::Create).unwrap());
    let writers: Vec<_> = (0..2)
        .map(|writer| {
            let root = root.clone();
            std::thread::spawn(move || {
                let cache = Projections::open(&root, Access::Write).unwrap();
                for n in 0..100 {
                    let name = format!("w{writer}-{n}");
                    while !cache.insert(&name, None, false, b"v").unwrap_or(false) {}
                    assert!(cache.touch(&name));
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    let cache = Projections::open(&root, Access::Write).unwrap();
    let rows = cache.rows();
    assert_eq!(rows.len(), 200);
    let seqs: std::collections::BTreeSet<i64> = rows.iter().map(|row| row.seq).collect();
    assert_eq!(seqs.len(), 200);
    assert_eq!(cache.newest_seq(), seqs.last().copied());
    drop(cache);
    let _ = fs::remove_dir_all(&root);
}

/// Maintenance's trim keeps the needed projections and the complete ones
/// their deltas apply to, and whatever was written or touched after the
/// sequence it read first; it removes the rest.
#[test]
fn a_trim_keeps_what_worktrees_stand_on_and_what_came_after() {
    let root = std::env::temp_dir().join(format!(
        "layrs-projection-cache-trim-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let tree = |n: u8| TreeId::parse(format!("blake3:{}", blake3::hash(&[n, 55]))).unwrap();
    let base = many(300, 3);
    let near = |n: usize| {
        let mut next = base.clone();
        next.remove(n);
        next
    };
    // 0 complete, 1 and 2 deltas to it, 3 complete, 4 a delta to it.
    save(&root, &tree(0), &tree(0), &base, None);
    save(&root, &tree(1), &tree(1), &near(1), None);
    save(&root, &tree(2), &tree(2), &near(2), None);
    let far = many(300, 4);
    save(&root, &tree(3), &tree(3), &far, None);
    let mut far_next = far.clone();
    far_next.remove(0);
    save(&root, &tree(4), &tree(4), &far_next, None);
    let through = newest_seq(&root).unwrap();
    // Written after the trim's snapshot: kept.
    let mut later = far.clone();
    later.remove(5);
    save(&root, &tree(5), &tree(5), &later, None);
    let needed = [tree(1).as_str().to_owned()].into_iter().collect();
    assert_eq!(trim(&root, &needed, through), 2);
    let cache = Projections::open(&root, Access::Write).unwrap();
    let mut kept: Vec<String> = cache.rows().into_iter().map(|row| row.root).collect();
    kept.sort();
    let mut expected: Vec<String> = [0, 1, 3, 5]
        .into_iter()
        .map(|n| tree(n).as_str().to_owned())
        .collect();
    expected.sort();
    assert_eq!(kept, expected);
    drop(cache);
    assert_eq!(load(&root, &tree(1), None), Some(near(1)));
    assert_eq!(load(&root, &tree(5), None), Some(later));
    assert_eq!(load(&root, &tree(2), None), None);
    let _ = fs::remove_dir_all(&root);
}

/// A complete projection removed as wrong no longer answers the deltas
/// bound to it from this process's memory.
#[test]
fn a_removed_base_no_longer_answers_its_deltas() {
    let root = std::env::temp_dir().join(format!(
        "layrs-projection-cache-forget-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let tree = |n: u8| TreeId::parse(format!("blake3:{}", blake3::hash(&[n, 77]))).unwrap();
    let base = many(300, 5);
    save(&root, &tree(0), &tree(0), &base, None);
    let mut next = base.clone();
    next.remove(7);
    save(&root, &tree(1), &tree(1), &next, None);
    // The base is read (and remembered), then removed.
    assert_eq!(load(&root, &tree(0), None), Some(base));
    remove(&root, &tree(0));
    assert_eq!(load(&root, &tree(1), None), None);
    let _ = fs::remove_dir_all(&root);
}

/// Positions handed out by a test: (pack 7, ordinal n) names the n-th
/// FileId of `files`, while `alive`.
struct Positions {
    files: Vec<(FileId, u64)>,
    alive: std::sync::atomic::AtomicBool,
}

impl FileRefs for Positions {
    fn reference(&self, file_id: &FileId, length: u64) -> Option<([u8; 32], u32)> {
        let at = self
            .files
            .iter()
            .position(|(known, known_length)| known == file_id && *known_length == length)?;
        Some(([7; 32], at as u32))
    }

    fn resolve(&self, pack: &[u8; 32], ordinal: u32) -> Option<(FileId, u64)> {
        (self.alive.load(std::sync::atomic::Ordering::Relaxed) && pack == &[7; 32])
            .then(|| self.files.get(ordinal as usize).cloned())
            .flatten()
    }
}

#[test]
fn files_named_by_position_are_smaller_and_need_the_positions() {
    let root = std::env::temp_dir().join(format!(
        "layrs-projection-cache-refs-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let tree = |n: u8| TreeId::parse(format!("blake3:{}", blake3::hash(&[n, 55]))).unwrap();
    let projection = many(300, 3);
    let files: Vec<(FileId, u64)> = projection
        .iter()
        .filter_map(|entry| match &entry.content {
            CheckoutProjectionContent::File {
                file_id,
                byte_length,
                ..
            } => Some((file_id.clone(), *byte_length)),
            _ => None,
        })
        .collect();
    let positions = Positions {
        files,
        alive: std::sync::atomic::AtomicBool::new(true),
    };
    // Complete forms both: without the positions, the first is no base.
    save(&root, &tree(1), &tree(1), &projection, Some(&positions));
    save(&root, &tree(0), &tree(0), &projection, None);
    let cache = Projections::open(&root, Access::Write).unwrap();
    let size = |n: u8| stored(&cache, tree(n).as_str()).unwrap().len();
    assert!(size(1) * 3 < size(0), "{} vs {}", size(1), size(0));
    assert_eq!(
        load(&root, &tree(1), Some(&positions)),
        Some(projection.clone())
    );
    // Without the positions: not read, and kept.
    assert_eq!(load(&root, &tree(1), None), None);
    assert!(stored(&cache, tree(1).as_str()).is_some());
    // A position whose pack is gone: unreadable, and removed.
    positions
        .alive
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(load(&root, &tree(1), Some(&positions)), None);
    assert!(stored(&cache, tree(1).as_str()).is_none());
    // Values without positions are read with or without them.
    assert_eq!(
        load(&root, &tree(0), Some(&positions)),
        Some(projection.clone())
    );
    assert_eq!(load(&root, &tree(0), None), Some(projection));
    drop(cache);
    let _ = fs::remove_dir_all(&root);
}

/// A replacement is a complete form written without reading a base (the
/// replaced value may be that base): deltas bound to the replaced bytes no
/// longer apply.
#[test]
fn a_replaced_base_is_complete_and_its_deltas_no_longer_apply() {
    let root = std::env::temp_dir().join(format!(
        "layrs-projection-cache-replace-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let tree = |n: u8| TreeId::parse(format!("blake3:{}", blake3::hash(&[n, 33]))).unwrap();
    let wrong = many(200, 8);
    save(&root, &tree(0), &tree(0), &wrong, None);
    let mut next = wrong.clone();
    next.remove(5);
    save(&root, &tree(1), &tree(1), &next, None);
    assert_eq!(load(&root, &tree(1), None), Some(next));
    let mut right = wrong.clone();
    right.remove(9);
    replace(&root, &tree(0), &tree(0), &right, None);
    assert_eq!(load(&root, &tree(0), None), Some(right));
    let cache = Projections::open(&root, Access::Write).unwrap();
    assert!(
        cache
            .rows()
            .iter()
            .any(|row| row.root == tree(0).as_str() && row.base.is_none())
    );
    assert_eq!(load(&root, &tree(1), None), None);
    assert!(stored(&cache, tree(1).as_str()).is_none());
    drop(cache);
    let _ = fs::remove_dir_all(&root);
}

/// A replacement that cannot be written (the database held by another
/// connection) leaves its root quarantined in this process: neither it nor
/// a delta through it answers, an unrelated save does not take it as a
/// base, and the next save of that root writes it again.
#[test]
fn a_failed_replacement_keeps_its_root_out_of_reach() {
    let root = std::env::temp_dir().join(format!(
        "layrs-projection-cache-quarantine-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let tree = |n: u8| TreeId::parse(format!("blake3:{}", blake3::hash(&[n, 44]))).unwrap();
    let wrong = many(200, 9);
    save(&root, &tree(0), &tree(0), &wrong, None);
    let mut next = wrong.clone();
    next.remove(5);
    save(&root, &tree(1), &tree(1), &next, None);
    assert_eq!(load(&root, &tree(1), None), Some(next.clone()));
    let mut right = wrong.clone();
    right.remove(9);
    {
        let blocker = rusqlite::Connection::open(super::super::derived_cache::path(&root)).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        replace(&root, &tree(0), &tree(0), &right, None);
        blocker.execute_batch("ROLLBACK").unwrap();
    }
    assert!(quarantined(&tree(0)));
    assert_eq!(load(&root, &tree(0), None), None);
    assert_eq!(load(&root, &tree(1), None), None);
    // An unrelated save does not take the quarantined root as its base.
    let mut other = wrong.clone();
    other.remove(20);
    save(&root, &tree(2), &tree(2), &other, None);
    let cache = Projections::open(&root, Access::Write).unwrap();
    assert!(
        cache
            .rows()
            .iter()
            .any(|row| row.root == tree(2).as_str() && row.base.is_none())
    );
    drop(cache);
    // The next save of that root writes it, and lifts the quarantine.
    save(&root, &tree(0), &tree(0), &right, None);
    assert!(!quarantined(&tree(0)));
    assert_eq!(load(&root, &tree(0), None), Some(right));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn applying_the_changes_between_two_projections_gives_the_second() {
    // A small deterministic generator: many random pairs, no sampling.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let pick = |seed: u64, count: u64| -> Vec<CheckoutProjectionEntry> {
        let mut map = std::collections::BTreeMap::new();
        let mut value = seed;
        for _ in 0..count {
            value = value
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let path = format!("d{}/f{}", value % 5, (value >> 8) % 40);
            let content = match (value >> 20) % 3 {
                0 => CheckoutProjectionContent::Symlink {
                    target: format!("t{}", (value >> 24) % 3),
                },
                kind => CheckoutProjectionContent::File {
                    file_id: FileId::from_bytes(&((value >> 26) % 4).to_le_bytes()),
                    byte_length: (value >> 30) % 4,
                    executable: kind == 2,
                },
            };
            map.insert(path, content);
        }
        map.into_iter()
            .map(|(path, content)| CheckoutProjectionEntry { path, content })
            .collect()
    };
    for _ in 0..500 {
        let (a, b) = (next(), next());
        let base = pick(a, a % 60);
        let target = pick(b, b % 60);
        let changes = changes_between(&base, &target)
            .into_iter()
            .map(|(path, content)| (path.to_owned(), content.cloned()))
            .collect();
        assert_eq!(apply(base.clone(), changes), Some(target.clone()));
        assert!(changes_between(&target, &target).is_empty());
    }
}

#[test]
fn malformed_projections_are_never_written_or_read() {
    let mut unsorted = entries();
    unsorted.swap(0, 1);
    assert!(!well_formed(&unsorted));
    let mut leaf_and_directory = entries();
    leaf_and_directory.insert(
        1,
        CheckoutProjectionEntry {
            path: "d".into(),
            content: CheckoutProjectionContent::Symlink { target: "x".into() },
        },
    );
    assert!(!well_formed(&leaf_and_directory));
    assert!(well_formed(&entries()));
}
