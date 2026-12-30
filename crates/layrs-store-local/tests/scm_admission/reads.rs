use super::*;

#[test]
fn seeded_reader_returns_all_typed_objects_entities_and_projections_without_mutation() {
    let root = unique_root("reader-all");
    let fixture = fixture();
    seed(&root, &fixture);
    let before = snapshot(&root);
    let store = open(&root).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();

    for object in &fixture.objects {
        match object {
            CanonicalObject::ChunkRaw(value) => {
                assert_eq!(reader.get_chunk(value.id()).unwrap(), Some(value.clone()))
            }
            CanonicalObject::FileManifest(value) => assert_eq!(
                reader.get_file_manifest(value.id()).unwrap(),
                Some(value.clone())
            ),
            CanonicalObject::Tree(value) => {
                assert_eq!(reader.get_tree(value.id()).unwrap(), Some(value.clone()))
            }
            CanonicalObject::Symlink(value) => {
                assert_eq!(reader.get_symlink(value.id()).unwrap(), Some(value.clone()))
            }
            CanonicalObject::Tombstone(value) => assert_eq!(
                reader.get_tombstone(value.id()).unwrap(),
                Some(value.clone())
            ),
            CanonicalObject::Step(value) => {
                assert_eq!(reader.get_step(value.id()).unwrap(), Some(value.clone()))
            }
            CanonicalObject::RepositoryView(value) => assert_eq!(
                reader.get_repository_view(value.id()).unwrap(),
                Some(value.clone())
            ),
            CanonicalObject::Conflict(value) => assert_eq!(
                reader.get_conflict(value.id()).unwrap(),
                Some(value.clone())
            ),
            CanonicalObject::Product(value) => {
                assert_eq!(reader.get_product(value.id()).unwrap(), Some(value.clone()))
            }
        }
    }

    assert_eq!(
        reader.get_space(fixture.space.id()).unwrap(),
        Some(fixture.space.clone())
    );
    assert_eq!(
        reader.get_layer(fixture.layer.id()).unwrap(),
        Some(fixture.layer.clone())
    );
    assert_eq!(
        reader
            .get_step_observation(fixture.observation.id())
            .unwrap(),
        Some(fixture.observation.clone())
    );
    assert_eq!(
        reader.get_operation(fixture.operation.id()).unwrap(),
        Some(fixture.operation.clone())
    );
    assert_eq!(
        reader.get_worktree(fixture.worktree.id()).unwrap(),
        Some(fixture.worktree.clone())
    );
    assert_eq!(
        reader.get_marker(fixture.marker.id()).unwrap(),
        Some(fixture.marker.clone())
    );
    assert_eq!(
        reader.get_release(fixture.release.id()).unwrap(),
        Some(fixture.release.clone())
    );
    assert_eq!(
        reader
            .get_release_publication(fixture.publication.id())
            .unwrap(),
        Some(fixture.publication.clone())
    );

    let manifest = fixture
        .objects
        .iter()
        .find_map(|object| match object {
            CanonicalObject::FileManifest(value) => Some(value),
            _ => None,
        })
        .unwrap();
    assert!(matches!(
        reader.file_availability(manifest.file_id()).unwrap(),
        FileAvailability::Present(_)
    ));
    let current = reader
        .current_repository_view(fixture.space.id())
        .unwrap()
        .unwrap();
    assert_eq!(current.generation(), 1);
    assert_eq!(
        current.view_id(),
        Some(fixture.operation.resulting_view_id())
    );
    assert_eq!(
        reader.operation_heads(fixture.space.id()).unwrap(),
        vec![fixture.operation.id().clone()]
    );
    assert_eq!(
        reader.initializer_in_space(fixture.space.id()).unwrap(),
        Some(fixture.operation.clone())
    );
    assert_eq!(
        reader
            .worktree_active_operation(fixture.worktree.id())
            .unwrap(),
        Some(fixture.operation.id().clone())
    );
    let step = fixture
        .objects
        .iter()
        .find_map(|object| match object {
            CanonicalObject::Step(value) => Some(value),
            _ => None,
        })
        .unwrap();
    assert!(
        reader
            .object_admitted_to_space(&StoreObjectId::Step(step.id().clone()), fixture.space.id())
            .unwrap()
    );
    assert_snapshot_eq(&snapshot(&root), &before);
    drop(reader);
    drop(store);
    cleanup(&root);
}

#[test]
fn a_layer_row_its_payload_disagrees_with_is_corruption() {
    let root = unique_root("reader-layer-row");
    let fixture = fixture();
    seed(&root, &fixture);
    let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE layers SET payload_json = json_set(payload_json, '$.spaceId', 'space:other')
              WHERE layer_id = ?1",
            [fixture.layer.id().as_str()],
        )
        .unwrap();
    checkpoint(&connection);
    drop(connection);

    let store = open(&root).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert_eq!(
        reader.get_layer(fixture.layer.id()).unwrap_err().code(),
        "corruption"
    );
    drop(reader);
    drop(store);
    cleanup(&root);
}

/// Availability, admission and existence are decided from verified bytes: a
/// registered copy that is damaged or missing is corruption, never an answer.
#[test]
fn decisions_about_a_damaged_or_missing_copy_are_corruption() {
    type Damage = fn(&CasLocation) -> std::io::Result<()>;
    for (damage, name) in [
        (CasLocation::flip_stored_byte as Damage, "damaged"),
        (CasLocation::remove_stored_copy as Damage, "missing"),
    ] {
        let fixture = fixture();
        for object in &fixture.objects {
            let id = object.object_id();
            if !matches!(
                id.kind(),
                StoreObjectKind::ChunkRaw | StoreObjectKind::Step | StoreObjectKind::Conflict
            ) {
                continue;
            }
            let root = unique_root("reader-copy");
            seed(&root, &fixture);
            damage(&located(&root, &id)).unwrap();
            let store = open(&root).unwrap();
            let reader = NativeScmReader::new(&store).unwrap();
            let error = match object {
                CanonicalObject::Conflict(value) => reader.conflict_exists(value.id()).unwrap_err(),
                CanonicalObject::Step(_) => reader
                    .object_admitted_to_space(&id, fixture.space.id())
                    .unwrap_err(),
                _ => reader
                    .file_availability(chunk_file_id(&fixture))
                    .unwrap_err(),
            };
            assert_eq!(error.code(), "corruption", "{name} {}", id.kind());
            drop(reader);
            drop(store);
            cleanup(&root);
        }
    }
}
