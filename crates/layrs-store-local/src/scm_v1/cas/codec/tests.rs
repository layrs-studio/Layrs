use super::*;
use layrs_core::scm::{FileId, RepoPathComponent, Tombstone, TreeEntry, TreeEntryTarget, TreeId};

#[test]
fn direct_envelopes_match_the_general_encoder() {
    let names = [
        "a",
        "B",
        "f1.txt",
        "caf\u{e9}",
        "\u{1f600}x",
        "quo\"te",
        "back\\slash",
        "tab\tname",
        "ctl\u{1}x",
        "z\u{7f}",
        "\u{2028}sep",
        "slash/no",
        "\u{fffd}",
        "space name",
    ];
    let mut entries = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let Ok(component) = RepoPathComponent::parse(*name) else {
            continue;
        };
        let id = format!("blake3:{}", blake3::hash(name.as_bytes()).to_hex());
        let target = if index % 2 == 0 {
            TreeEntryTarget::file(FileId::parse(id).unwrap())
        } else {
            TreeEntryTarget::tree(TreeId::parse(id).unwrap())
        };
        entries.push(TreeEntry::new(component, target, index % 3 == 0));
    }
    assert!(entries.len() >= 10);
    for count in [0, 1, entries.len()] {
        let tree = Tree::new(entries[..count].to_vec()).unwrap();
        let general = encode_envelope(StoreObjectKind::Tree, tree.id().as_str(), &tree).unwrap();
        let object = CanonicalObject::Tree(tree.clone());
        assert_eq!(encode_object(&object).unwrap(), general);
        let id = StoreObjectId::Tree(tree.id().clone());
        assert_eq!(validate_stored_bytes(&id, &general).unwrap(), object);
        // One altered byte (a space) is not canonical.
        let mut spaced = general.clone();
        spaced.insert(1, b' ');
        assert!(validate_stored_bytes(&id, &spaced).is_err());
    }
    let chunks = [b"ab".as_slice(), b"c"].map(|bytes| Chunk::new(bytes.to_vec()).unwrap());
    for count in 0..=2 {
        let manifest = layrs_core::scm::FileManifest::from_chunks(
            layrs_core::scm::ChunkingDescriptor::deterministic_fixed(1024 * 1024).unwrap(),
            &chunks[..count],
        )
        .unwrap();
        let general = encode_envelope(
            StoreObjectKind::FileManifest,
            manifest.id().as_str(),
            &manifest,
        )
        .unwrap();
        assert_eq!(
            encode_object(&CanonicalObject::FileManifest(manifest)).unwrap(),
            general
        );
    }
}

/// Bytes stored under an id are that object only in their canonical
/// envelope, with its kind, its id and its value.
#[test]
fn an_envelope_of_another_object_is_refused() {
    let symlink = CanonicalObject::Symlink(Symlink::new("target").unwrap());
    let tombstone = CanonicalObject::Tombstone(Tombstone::new(None).unwrap());
    let tree = CanonicalObject::Tree(Tree::new(vec![]).unwrap());
    for object in [&symlink, &tombstone, &tree] {
        let id = object.object_id();
        let bytes = encode_object(object).unwrap();
        assert_eq!(validate_stored_bytes(&id, &bytes).unwrap(), *object);
        let edited = |edit: &dyn Fn(&mut serde_json::Value)| {
            let mut envelope = serde_json::from_slice(&bytes).unwrap();
            edit(&mut envelope);
            let bytes = serde_jcs::to_vec(&envelope).unwrap();
            validate_stored_bytes(&id, &bytes).unwrap_err().code()
        };
        assert_eq!(edited(&|e| e["kind"] = "step".into()), "cas_kind_mismatch");
        let other = format!("blake3:{}", "b".repeat(64));
        assert_eq!(
            edited(&|e| e["objectId"] = other.clone().into()),
            "cas_id_mismatch"
        );
        assert_eq!(edited(&|e| e["value"] = 1.into()), "cas_corruption");
        assert_eq!(
            validate_stored_bytes(&id, b"{").unwrap_err().code(),
            "cas_corruption"
        );
    }
    let bytes = encode_object(&symlink).unwrap();
    assert_eq!(
        validate_stored_bytes(&tombstone.object_id(), &bytes)
            .unwrap_err()
            .code(),
        "cas_kind_mismatch"
    );
}
