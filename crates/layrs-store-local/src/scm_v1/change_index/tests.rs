use super::super::checkout::CheckoutProjectionContent;
use super::codec::{MAGIC, decode, encode};
use super::*;
use std::fs;

fn temp() -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("layrs-change-index-{}", uuid_like()));
    fs::create_dir_all(path.join("metadata")).unwrap();
    path
}
fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}-{}",
        std::process::id(),
        now(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
fn worktree() -> WorktreeId {
    WorktreeId::parse("worktree:00000000-0000-4000-8000-000000000001".to_owned()).unwrap()
}
fn entry(stat: StatKey, verified_at: i64) -> IndexEntry {
    IndexEntry {
        file_id: FileId::from_bytes(b"x"),
        length: stat.length,
        executable: false,
        stat,
        verified_at,
        native: None,
    }
}
fn stat(modified: i64) -> StatKey {
    StatKey {
        length: 1,
        modified,
        created: Some(1),
        inode: None,
        changed: None,
        mode: None,
    }
}
fn file(path: &str, content: &[u8], length: u64) -> CheckoutProjectionEntry {
    CheckoutProjectionEntry {
        path: path.into(),
        content: CheckoutProjectionContent::File {
            file_id: FileId::from_bytes(content),
            byte_length: length,
            executable: false,
        },
    }
}
fn tree(name: &[u8]) -> TreeId {
    TreeId::from_digest_bytes(blake3::hash(name).as_bytes())
}

#[test]
fn binary_round_trips_every_field_and_rejects_damage() {
    let store = temp();
    let id = worktree();
    ChangeIndex::enable(&store, &id, &store).unwrap();
    let mut index = ChangeIndex::load(&store, &id).unwrap();
    let full = StatKey {
        length: 7,
        modified: -5,
        created: Some(3),
        inode: Some(u64::MAX),
        changed: Some(i64::MIN),
        mode: Some(0o755),
    };
    let mut rich = entry(full, 99);
    rich.length = 7;
    rich.executable = true;
    rich.native = Some(42);
    index.insert("d/rich".into(), rich.clone());
    index.insert("plain".into(), entry(stat(10), 20));
    index.insert("plain2".into(), entry(stat(i64::MAX), i64::MIN));
    let mut mismatched = entry(stat(1), 2);
    mismatched.length = 8;
    index.insert("d/rich2".into(), mismatched);
    index.save(&store).unwrap();
    let bound = stored_bytes(&store, &id);
    assert!(bound.starts_with(MAGIC));
    let reloaded = ChangeIndex::load(&store, &id).unwrap();
    assert!(reloaded.same_entries(&index));
    // Truncated or extended documents are refused.
    let body = &bound[..bound.len() - 32];
    for damaged in [&body[..body.len() - 1], &[body, &[0][..]].concat()[..]] {
        let mut bytes = damaged.to_vec();
        bytes.extend_from_slice(blake3::hash(damaged).as_bytes());
        assert!(decode(&bytes, &id).is_none());
    }
    // So is an intact document in another encoding.
    let mut other = body.to_vec();
    other[..MAGIC.len()].copy_from_slice(b"LYRSIDX0");
    other.extend_from_slice(blake3::hash(&other).as_bytes());
    assert!(decode(&other, &id).is_none());
    // A damaged binary index loads empty: every file is read.
    index.save(&store).unwrap();
    let mut bytes = stored_bytes(&store, &id);
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    store_bytes(&store, &id, &bytes);
    assert!(ChangeIndex::load(&store, &id).unwrap().is_empty());
    let _ = fs::remove_dir_all(&store);
}

#[test]
fn disabled_until_enabled_and_round_trips() {
    let store = temp();
    let id = worktree();
    assert!(ChangeIndex::load(&store, &id).is_none());
    ChangeIndex::enable(&store, &id, &store).unwrap();
    let mut index = ChangeIndex::load(&store, &id).unwrap();
    assert!(index.is_empty());
    index.insert("a.txt".into(), entry(stat(10), 10 + 3_000_000_000));
    index.save(&store).unwrap();
    let reloaded = ChangeIndex::load(&store, &id).unwrap();
    assert_eq!(reloaded.entry("a.txt"), index.entry("a.txt"));
    // Enabling again keeps the entries.
    ChangeIndex::enable(&store, &id, &store).unwrap();
    assert_eq!(ChangeIndex::load(&store, &id).unwrap().len(), 1);
    // An index that is removed leaves no early copy.
    load_early(&store, &id);
    ChangeIndex::remove(&store, &id);
    assert!(ChangeIndex::load(&store, &id).is_none());
    let _ = fs::remove_dir_all(store);
}

/// As `prefetch` leaves it when the index was still empty.
fn load_early(store: &Path, id: &WorktreeId) {
    let old = ChangeIndex::empty(id);
    let loading = std::thread::spawn(|| Some(old));
    *prefetched().lock().unwrap() = Some((store.to_path_buf(), id.clone(), loading));
}

/// A save waits for its database, for a second at most. Meanwhile another project
/// reads its index, and the old one of this project is loaded early.
#[test]
fn a_save_keeps_no_other_project_waiting_and_leaves_no_older_index() {
    let (store, other, id) = (temp(), temp(), worktree());
    ChangeIndex::enable(&store, &id, &store).unwrap();
    let mut index = ChangeIndex::load(&store, &id).unwrap();
    index.insert("a.txt".into(), entry(stat(10), 10 + 3_000_000_000));
    let writer = rusqlite::Connection::open(super::super::derived_cache::path(&store)).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    std::thread::scope(|scope| {
        let saving = scope.spawn(|| index.save(&store));
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            assert!(ChangeIndex::load(&other, &id).is_none());
        }
        load_early(&store, &id);
        drop(writer);
        saving.join().unwrap().expect("the other project waited");
    });
    assert_eq!(ChangeIndex::load(&store, &id).unwrap().len(), 1);
    for store in [store, other] {
        let _ = fs::remove_dir_all(store);
    }
}

#[test]
fn racy_or_different_stats_are_never_trusted() {
    let store = temp();
    let id = worktree();
    ChangeIndex::enable(&store, &id, &store).unwrap();
    let mut index = ChangeIndex::load(&store, &id).unwrap();
    let margin = index.margin_nanos;
    index.insert("old".into(), entry(stat(0), margin + 1));
    index.insert("racy".into(), entry(stat(0), margin));
    assert!(index.trusted("old", &stat(0)).is_some());
    assert!(
        index.trusted("racy", &stat(0)).is_none(),
        "same tick as proof"
    );
    assert!(index.trusted("old", &stat(1)).is_none(), "other mtime");
    let mut grown = stat(0);
    grown.length = 2;
    assert!(index.trusted("old", &grown).is_none(), "other length");
    assert!(index.trusted("missing", &stat(0)).is_none());
    let _ = fs::remove_dir_all(store);
}

#[cfg(windows)]
#[test]
fn listing_and_metadata_derive_the_same_key() {
    use std::os::windows::fs::MetadataExt;
    let store = temp();
    let file = store.join("file.txt");
    fs::write(&file, b"content").unwrap();
    let metadata = fs::metadata(&file).unwrap();
    assert_eq!(
        StatKey::of(&metadata),
        StatKey::from_listing(
            metadata.len(),
            metadata.last_write_time() as i64,
            metadata.creation_time() as i64,
            metadata.file_attributes(),
        )
    );
    let _ = fs::remove_dir_all(store);
}

#[test]
fn damaged_or_foreign_index_reads_as_empty() {
    let store = temp();
    let id = worktree();
    ChangeIndex::enable(&store, &id, &store).unwrap();
    store_bytes(&store, &id, b"{not json");
    let index = ChangeIndex::load(&store, &id).unwrap();
    assert!(index.is_empty());
    assert_eq!(index.margin_nanos, super::stat::COARSE_MARGIN_NANOS);
    // The capture that fills it again keeps the volume's own margin.
    let mut refilled = ChangeIndex::load(&store, &id).unwrap();
    refilled.restore_margin(&store);
    refilled.insert("a".into(), entry(stat(0), i64::MAX));
    refilled.save(&store).unwrap();
    let reloaded = ChangeIndex::load(&store, &id).unwrap();
    assert_eq!(reloaded.margin_nanos, margin_nanos(&store));
    assert_eq!(reloaded.len(), 1);
    let other =
        WorktreeId::parse("worktree:00000000-0000-4000-8000-000000000002".to_owned()).unwrap();
    let mut foreign = ChangeIndex::load(&store, &id).unwrap();
    foreign.worktree_id = other;
    foreign.insert("a".into(), entry(stat(0), i64::MAX));
    let bytes = encode(&foreign);
    store_bytes(&store, &id, &bytes);
    assert!(ChangeIndex::load(&store, &id).unwrap().is_empty());
    let _ = fs::remove_dir_all(store);
}

#[test]
fn a_bound_index_omits_what_the_projection_holds_and_trusts_it_only_once_resolved() {
    let store = temp();
    let id = worktree();
    ChangeIndex::enable(&store, &id, &store).unwrap();
    let mut index = ChangeIndex::load(&store, &id).unwrap();
    let margin = index.margin_nanos;
    let projection = vec![
        file("a.txt", b"a", 1),
        file("b.txt", b"b", 1),
        CheckoutProjectionEntry {
            path: "link".into(),
            content: CheckoutProjectionContent::Symlink {
                target: "a.txt".into(),
            },
        },
    ];
    let proven = |content: &[u8]| IndexEntry {
        file_id: FileId::from_bytes(content),
        length: 1,
        executable: false,
        stat: stat(0),
        verified_at: margin + 1,
        native: None,
    };
    // a.txt equals the projection, b.txt was edited, c.txt is new.
    index.insert("a.txt".into(), proven(b"a"));
    index.insert("b.txt".into(), proven(b"B"));
    index.insert("c.txt".into(), proven(b"c"));
    let base = tree(b"base");
    // The same header, matching no entry.
    let mut unmatched = index.clone();
    unmatched.bind(&base, &[]);
    index.bind(&base, &projection);
    assert_eq!(index.bound_tree(), Some(&base));
    index.save(&store).unwrap();
    // One FileId (32 bytes) and its length fewer.
    assert!(encode(&index).len() + 32 <= encode(&unmatched).len());

    let mut loaded = ChangeIndex::load(&store, &id).unwrap();
    assert!(loaded.has_unresolved());
    // Not resolved: a.txt is read again; the explicit entries are trusted.
    assert!(loaded.trusted("a.txt", &stat(0)).is_none());
    assert_eq!(loaded.trusted("b.txt", &stat(0)), index.entry("b.txt"));
    assert_eq!(loaded.trusted("c.txt", &stat(0)), index.entry("c.txt"));
    assert_eq!(loaded.len(), 3);
    // Another projection resolves nothing.
    let mut changed = projection.clone();
    changed[0] = file("a.txt", b"x", 1);
    assert!(!loaded.resolve(&changed));
    assert!(loaded.trusted("a.txt", &stat(0)).is_none());
    assert!(!loaded.is_bound_to(&projection_digest(&changed)));
    assert!(loaded.is_bound_to(&projection_digest(&projection)));
    // The exact projection resolves it, back to the saved index.
    assert!(loaded.resolve(&projection));
    assert!(!loaded.has_unresolved());
    assert_eq!(loaded.trusted("a.txt", &stat(0)), index.entry("a.txt"));
    assert!(loaded.same_entries(&index));

    // Saving unresolved entries under the same binding keeps them.
    let unresolved = ChangeIndex::load(&store, &id).unwrap();
    unresolved.save(&store).unwrap();
    let mut again = ChangeIndex::load(&store, &id).unwrap();
    assert!(again.resolve(&projection));
    assert!(again.same_entries(&index));
    // Binding to another projection drops them (read again, never wrong).
    let mut rebound = ChangeIndex::load(&store, &id).unwrap();
    rebound.bind(&tree(b"next"), &changed);
    assert!(rebound.entry("a.txt").is_none());
    assert!(!rebound.has_unresolved());
    assert_eq!(rebound.len(), 2);
    let _ = fs::remove_dir_all(store);
}

#[test]
fn a_bound_entry_keeps_a_listed_length_that_differs_and_a_native_number() {
    let store = temp();
    let id = worktree();
    ChangeIndex::enable(&store, &id, &store).unwrap();
    let mut index = ChangeIndex::load(&store, &id).unwrap();
    let projection = vec![file("p", b"p", 5)];
    let mut listed = stat(7);
    listed.length = 9;
    listed.inode = Some(3);
    listed.mode = Some(1);
    index.insert(
        "p".into(),
        IndexEntry {
            file_id: FileId::from_bytes(b"p"),
            length: 5,
            executable: false,
            stat: listed,
            verified_at: 77,
            native: Some(12),
        },
    );
    let base = tree(b"base");
    index.bind(&base, &projection);
    index.save(&store).unwrap();
    let mut loaded = ChangeIndex::load(&store, &id).unwrap();
    assert!(loaded.entry("p").is_none());
    assert!(loaded.resolve(&projection));
    assert_eq!(loaded.entry("p"), index.entry("p"));
    let _ = fs::remove_dir_all(store);
}

#[test]
fn a_projection_digest_covers_every_field_and_the_order() {
    let a = vec![file("a", b"a", 1), file("b", b"b", 1)];
    let digest = projection_digest(&a);
    let mut executable = a.clone();
    if let CheckoutProjectionContent::File {
        executable: bit, ..
    } = &mut executable[1].content
    {
        *bit = true;
    }
    let variants = [
        vec![file("a", b"a", 1)],
        vec![file("a", b"a", 1), file("b", b"b", 2)],
        vec![file("a", b"a", 1), file("c", b"b", 1)],
        vec![file("b", b"b", 1), file("a", b"a", 1)],
        executable,
    ];
    for variant in variants {
        assert_ne!(projection_digest(&variant), digest);
    }
    assert_eq!(projection_digest(&a.clone()), digest);
}

/// The stored bytes of an index (tests that damage them).
fn stored_bytes(store_root: &Path, worktree_id: &WorktreeId) -> Vec<u8> {
    match table::get(store_root, worktree_id.as_str(), u64::MAX) {
        Stored::Present(bytes) => bytes,
        _ => panic!("no stored index"),
    }
}

fn store_bytes(store_root: &Path, worktree_id: &WorktreeId, bytes: &[u8]) {
    table::put(store_root, &[(worktree_id.as_str(), bytes)]).unwrap();
}
