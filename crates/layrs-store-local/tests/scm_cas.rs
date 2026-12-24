use layrs_core::scm::{
    Chunk, ChunkingDescriptor, ConflictId, FileManifest, LayerHeadSet, LayerId, ObjectId,
    RepoPathComponent, RepositoryView, SpaceId, Step, StoreId, Symlink, Tombstone, Tree, TreeEntry,
    TreeEntryTarget, canonical_json,
};
use layrs_store::scm::{
    CanonicalConflict, CanonicalObject, StoreObjectId, TransactionId, WriteBatch,
};
use layrs_store_local::scm_v1::{
    CasError, CasLocation, CasResult, InstallOutcome, NativeCas, NativeCasWriter, NativeStoreOpen,
    PutItem, init, open as open_store, open_audit, open_exclusive, plant_records,
    set_inline_pack_limit,
};
use std::fs;
use std::path::Path;
#[cfg(windows)]
use std::process::Command;

mod common;
use common::TestRoot;

fn fixture_objects() -> Vec<CanonicalObject> {
    let chunk = Chunk::new(b"native cas bytes".to_vec()).unwrap();
    let manifest =
        FileManifest::from_chunks(ChunkingDescriptor::single(), std::slice::from_ref(&chunk))
            .unwrap();
    let conflict = fixture_conflict();
    let tree = Tree::new(vec![
        TreeEntry::new(
            RepoPathComponent::parse("file.txt").unwrap(),
            TreeEntryTarget::file(manifest.file_id().clone()),
            false,
        ),
        TreeEntry::new(
            RepoPathComponent::parse("conflict.txt").unwrap(),
            TreeEntryTarget::conflict(conflict.id().clone()),
            false,
        ),
    ])
    .unwrap();
    let symlink = Symlink::new("../shared/file.txt").unwrap();
    let tombstone = Tombstone::new(Some(
        ObjectId::parse("blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .unwrap(),
    ))
    .unwrap();
    let step = Step::new(vec![], tree.id().clone()).unwrap();
    let view = RepositoryView::new(
        SpaceId::parse("space:cas-tests").unwrap(),
        vec![
            LayerHeadSet::new(
                LayerId::parse("layer:main").unwrap(),
                vec![step.id().clone()],
            )
            .unwrap(),
        ],
        vec![],
        vec![],
        vec![],
    )
    .unwrap();
    vec![
        CanonicalObject::ChunkRaw(chunk),
        CanonicalObject::FileManifest(manifest),
        CanonicalObject::Tree(tree),
        CanonicalObject::Symlink(symlink),
        CanonicalObject::Tombstone(tombstone),
        CanonicalObject::Step(step),
        CanonicalObject::RepositoryView(view),
        CanonicalObject::Conflict(conflict),
    ]
}

fn fixture_conflict() -> CanonicalConflict {
    let payload = serde_json::json!({
        "schemaVersion": "layrs.conflict.opaque.v1",
        "opaque": {"kind": "test", "sides": [1, 2]}
    });
    let payload_bytes = canonical_json(&payload).unwrap();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layrs-conflict-v1");
    hasher.update(&[0]);
    hasher.update(&payload_bytes);
    let id = ConflictId::parse(format!("blake3:{}", hasher.finalize().to_hex())).unwrap();
    let mut document = payload;
    document
        .as_object_mut()
        .unwrap()
        .insert("conflictId".into(), id.to_string().into());
    CanonicalConflict::new(id, canonical_json(&document).unwrap()).unwrap()
}

fn init_handle(root: &TestRoot) -> NativeStoreOpen {
    init(root.path(), StoreId::parse("store:cas").unwrap()).unwrap()
}

/// Registers `objects`, whatever they reference.
fn plant(root: &TestRoot, label: &str, objects: &[CanonicalObject]) -> Vec<InstallOutcome> {
    let transaction = TransactionId::new(format!("transaction:{label}")).unwrap();
    let batch = WriteBatch::new(transaction, objects.to_vec(), vec![], vec![], vec![]).unwrap();
    plant_records(root.path(), &batch).unwrap()
}

/// Writes `objects` without registering them.
fn put_all(
    cas: &NativeCasWriter<'_>,
    objects: &[CanonicalObject],
) -> Vec<CasResult<InstallOutcome>> {
    let mut items = objects.iter();
    cas.put_ordered::<()>(|| items.next().map(|object| Ok(PutItem::Borrowed(object))))
        .unwrap()
}

/// A chunk too large for a pack: stored in a file of its own.
fn loose_chunk(byte: u8) -> CanonicalObject {
    CanonicalObject::ChunkRaw(Chunk::new(vec![byte; 2 * 1024 * 1024]).unwrap())
}

#[test]
fn cas_open_requires_a_ready_handle_and_never_bootstraps_paths() {
    let absent = TestRoot::new("absent-gate");
    assert!(open_store(absent.path()).is_err());
    assert!(!absent.path().exists());

    let unknown = TestRoot::new("unknown-gate");
    fs::create_dir_all(unknown.path()).unwrap();
    fs::write(unknown.path().join("foreign.data"), b"foreign").unwrap();
    assert!(open_store(unknown.path()).is_err());
    assert!(!unknown.path().join("objects").exists());
    assert!(!unknown.path().join("staging").exists());

    let ready = TestRoot::new("ready-gate");
    let handle = init_handle(&ready);
    fs::remove_dir_all(handle.layout().objects_dir()).unwrap();
    assert!(NativeCas::open(&handle).is_err());
    assert!(!handle.layout().objects_dir().exists());
}

/// A batch is durable at its end (journal-ordered on NTFS, coalesced
/// directory syncs elsewhere or when forced): every object reads back
/// exactly, from its pack or, too large for one, from its shard path; the
/// Store scrubs clean, nothing stays staged, and a second batch writes none
/// of them again.
#[test]
fn a_batch_of_every_kind_reads_back_in_each_durability_mode() {
    for mode in [None, Some("coalesced"), Some("per-object")] {
        for pack_file in [false, true] {
            let root = TestRoot::new("batch");
            drop(init_handle(&root));
            if pack_file {
                set_inline_pack_limit(root.path(), Some(0));
            }
            let mut objects = fixture_objects();
            for index in 0..300_u32 {
                objects.push(CanonicalObject::ChunkRaw(
                    Chunk::new(format!("batch chunk {index}").into_bytes()).unwrap(),
                ));
            }
            let packed = objects.len();
            objects.extend([loose_chunk(1), loose_chunk(2)]);
            match mode {
                // Process-wide, but every mode is correct for concurrent tests.
                Some(value) => unsafe { std::env::set_var("LAYRS_CAS_BATCH_DURABILITY", value) },
                None => unsafe { std::env::remove_var("LAYRS_CAS_BATCH_DURABILITY") },
            }
            let first = plant(&root, "first", &objects);
            let second = plant(&root, "second", &objects);
            unsafe { std::env::remove_var("LAYRS_CAS_BATCH_DURABILITY") };
            assert_eq!(first.len(), objects.len());
            assert!(first.iter().all(|outcome| !outcome.existed), "{mode:?}");
            assert!(second.iter().all(|outcome| outcome.existed), "{mode:?}");

            let store = open_store(root.path()).unwrap();
            let cas = NativeCas::open(&store).unwrap();
            for (index, object) in objects.iter().enumerate() {
                let id = object.object_id();
                assert!(cas.contains(&id).unwrap());
                cas.verify(&id).unwrap();
                assert_eq!(cas.read(&id).unwrap(), *object);
                let location = cas.locate(&id).unwrap().unwrap();
                if index < packed {
                    assert_eq!(
                        matches!(location, CasLocation::Packed { .. }),
                        pack_file,
                        "{location:?}"
                    );
                } else {
                    let digest = id.as_str().strip_prefix("blake3:").unwrap();
                    let shard = Path::new("chunk_raw")
                        .join(&digest[0..2])
                        .join(&digest[2..4])
                        .join(digest);
                    assert_eq!(location.path(), cas.objects_dir().join(shard));
                    let CanonicalObject::ChunkRaw(chunk) = object else {
                        unreachable!()
                    };
                    assert_eq!(fs::read(location.path()).unwrap(), chunk.bytes());
                }
            }
            let report = cas.scrub().unwrap();
            assert!(report.is_clean(), "{mode:?}: {:?}", report.issues);
            // The fixture's manifest is kept with its chunk, as one record.
            assert_eq!(report.checked_objects, objects.len() as u64 - 1);
            let staged: Vec<_> = fs::read_dir(cas.staging_dir())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(staged, [".lease"], "{mode:?}");
        }
    }
}

#[test]
fn the_same_object_several_times_in_a_batch_is_written_once() {
    let root = TestRoot::new("repeated");
    drop(init_handle(&root));
    let exclusive = open_exclusive(root.path()).unwrap();
    let cas = NativeCas::open_exclusive(&exclusive).unwrap();
    let small = CanonicalObject::ChunkRaw(Chunk::new(b"repeated".to_vec()).unwrap());
    let written = put_all(&cas, &vec![small; 16])
        .into_iter()
        .filter(|outcome| !outcome.as_ref().unwrap().existed)
        .count();
    assert_eq!(written, 1);
    // Concurrent installs of one loose file: the first publishes it, the
    // others take it.
    let CanonicalObject::ChunkRaw(chunk) = loose_chunk(42) else {
        unreachable!()
    };
    for outcome in put_all(&cas, &vec![CanonicalObject::ChunkRaw(chunk.clone()); 16]) {
        assert_eq!(fs::read(outcome.unwrap().path).unwrap(), chunk.bytes());
    }
}

#[test]
fn a_tampered_loose_file_is_reported_and_never_overwritten() {
    let root = TestRoot::new("tamper");
    drop(init_handle(&root));
    let object = loose_chunk(9);
    let id = object.object_id();
    let path = plant(&root, "original", std::slice::from_ref(&object))[0]
        .path
        .clone();
    fs::write(&path, b"tampered").unwrap();

    let exclusive = open_exclusive(root.path()).unwrap();
    let cas = NativeCas::open_exclusive(&exclusive).unwrap();
    assert!(matches!(cas.verify(&id), Err(CasError::IdMismatch { .. })));
    assert_eq!(
        put_all(&cas, &[object])[0].as_ref().unwrap_err().code(),
        "cas_existing_object_mismatch"
    );
    assert_eq!(fs::read(&path).unwrap(), b"tampered");
    let scrub = cas.scrub().unwrap();
    assert_eq!(scrub.issues.len(), 1, "{:?}", scrub.issues);
    assert_eq!(scrub.issues[0].code, "cas_id_mismatch");
}

#[test]
fn staging_files_of_a_dead_process_are_recovered() {
    let root = TestRoot::new("orphan");
    drop(init_handle(&root));
    let staging = root.path().join("staging");
    fs::write(staging.join("scm-v1-dead.pending"), b"half an object").unwrap();
    let exclusive = open_exclusive(root.path()).unwrap();
    let cas = NativeCas::open_exclusive(&exclusive).unwrap();
    assert_eq!(cas.recover_staging().unwrap(), 1);
    let remaining: Vec<_> = fs::read_dir(&staging)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(remaining, [".lease"]);
}

#[test]
fn one_file_keeps_its_two_manifests() {
    let root = TestRoot::new("manifests");
    drop(init_handle(&root));
    let chunk = Chunk::new(b"same logical file".to_vec()).unwrap();
    let first =
        FileManifest::from_chunks(ChunkingDescriptor::single(), std::slice::from_ref(&chunk))
            .unwrap();
    let second = FileManifest::from_chunks(
        ChunkingDescriptor::deterministic_fixed(chunk.byte_length()).unwrap(),
        std::slice::from_ref(&chunk),
    )
    .unwrap();
    assert_eq!(first.file_id(), second.file_id());
    assert_ne!(first.id(), second.id());
    plant(
        &root,
        "two-manifests",
        &[
            CanonicalObject::ChunkRaw(chunk),
            CanonicalObject::FileManifest(first.clone()),
            CanonicalObject::FileManifest(second.clone()),
        ],
    );
    let store = open_store(root.path()).unwrap();
    let cas = NativeCas::open(&store).unwrap();
    for manifest in [first, second] {
        assert_eq!(
            cas.read(&StoreObjectId::FileManifest(manifest.id().clone()))
                .unwrap(),
            CanonicalObject::FileManifest(manifest)
        );
    }
}

#[test]
fn verified_chunk_stream_stays_on_its_pinned_handle_when_path_is_replaced() {
    let root = TestRoot::new("pinned-stream");
    drop(init_handle(&root));
    let object = loose_chunk(17);
    let CanonicalObject::ChunkRaw(chunk) = &object else {
        unreachable!()
    };
    let path = plant(&root, "streamed", std::slice::from_ref(&object))[0]
        .path
        .clone();

    let audit = open_audit(root.path()).unwrap();
    let cas = NativeCas::open_audit(&audit).unwrap();
    let replacement = path.with_extension("replaced-during-stream");
    let mut replaced = false;
    let mut observed = 0_u64;
    let length = cas
        .stream_verified_chunk(chunk.id(), |bytes| {
            observed += bytes.len() as u64;
            if !replaced {
                fs::rename(&path, &replacement).unwrap();
                fs::write(&path, b"hostile replacement").unwrap();
                replaced = true;
            }
        })
        .unwrap();
    assert!(replaced);
    assert_eq!(length, chunk.byte_length());
    assert_eq!(observed, chunk.byte_length());
    assert_eq!(fs::read(&path).unwrap(), b"hostile replacement");
}

#[test]
fn publication_never_follows_a_preplaced_directory_link() {
    let small = CanonicalObject::ChunkRaw(Chunk::new(b"must stay inside".to_vec()).unwrap());
    for (directory, object) in [("chunk_raw", loose_chunk(3)), ("packs", small)] {
        let root = TestRoot::new("linked-directory");
        drop(init_handle(&root));
        set_inline_pack_limit(root.path(), Some(0));
        let exclusive = open_exclusive(root.path()).unwrap();
        let cas = NativeCas::open_exclusive(&exclusive).unwrap();
        let outside = TestRoot::created("outside");
        let link = cas.objects_dir().join(directory);
        create_directory_link(outside.path(), &link);
        assert!(put_all(&cas, &[object]).iter().any(Result::is_err));
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        remove_directory_link(&link);
    }
}

#[cfg(unix)]
fn create_directory_link(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[cfg(windows)]
fn create_directory_link(target: &Path, link: &Path) {
    let status = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status()
        .unwrap();
    assert!(status.success());
}

#[cfg(unix)]
fn remove_directory_link(link: &Path) {
    fs::remove_file(link).unwrap();
}

#[cfg(windows)]
fn remove_directory_link(link: &Path) {
    fs::remove_dir(link).unwrap();
}
