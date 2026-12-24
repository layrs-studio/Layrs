mod worktree_support;
use layrs_client_core::native_scm::*;
use layrs_core::scm::*;
use layrs_store::scm::{
    CanonicalObject, EntityRecord, OperationHeadsCas, RepositoryViewCas, ScmReader, ScmRepository,
    SpaceObjectAdmission, StoreMutation, WorktreeActiveOperationCas, WriteBatch,
};
use layrs_store_local::scm_v1::{self, FsckOptions, NativeScmReader, NativeScmRepository};
use std::{collections::BTreeSet, fs};
use worktree_support::*;

// Exercise admitted historical states directly through the Store publication
// contract. No journal or physical checkout is fabricated by this helper.
fn publish_state(
    workspace: &NativeWorkspace,
    state: WorktreeViewState,
    mut objects: Vec<CanonicalObject>,
) -> RepositoryViewId {
    let before = workspace.state().unwrap();
    let store = workspace.open_store().unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let current = reader
        .current_repository_view(before.space.id())
        .unwrap()
        .unwrap();
    let heads = reader.operation_heads(before.space.id()).unwrap();
    let states = before
        .view
        .worktrees()
        .iter()
        .map(|old| {
            if old.worktree_id() == state.worktree_id() {
                state.clone()
            } else {
                old.clone()
            }
        })
        .collect();
    let view = RepositoryView::new(
        before.space.id().clone(),
        before.view.layer_heads().to_vec(),
        before.view.marker_ids().to_vec(),
        before.view.release_ids().to_vec(),
        states,
    )
    .unwrap();
    let stamp = MutationStamp::fresh().unwrap();
    let operation = Operation::new(
        stamp.operation_id.clone(),
        before.space.id().clone(),
        vec![before.operation.id().clone()],
        view.id().clone(),
        OperationKind::Restore,
        "Retained Worktree state fixture",
        vec![],
        None,
        None,
        stamp.timestamp,
        Metadata::empty(),
    )
    .unwrap();
    objects.push(CanonicalObject::RepositoryView(view.clone()));
    let admissions = objects
        .iter()
        .map(|object| SpaceObjectAdmission::new(before.space.id().clone(), object.object_id()))
        .collect();
    let next_heads = heads
        .iter()
        .filter(|id| *id != before.operation.id())
        .cloned()
        .chain([operation.id().clone()])
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let batch = WriteBatch::new(
        stamp.transaction_id,
        objects,
        vec![EntityRecord::Operation(operation.clone())],
        admissions,
        vec![
            StoreMutation::RepositoryView(
                RepositoryViewCas::new(
                    before.space.id().clone(),
                    current.generation(),
                    current.view_id().cloned(),
                    view.id().clone(),
                )
                .unwrap(),
            ),
            StoreMutation::OperationHeads(
                OperationHeadsCas::new(
                    before.space.id().clone(),
                    heads,
                    operation.id().clone(),
                    next_heads,
                )
                .unwrap(),
            ),
            StoreMutation::WorktreeActiveOperation(
                WorktreeActiveOperationCas::new(
                    workspace.worktree_id().clone(),
                    before.operation.id().clone(),
                    operation.id().clone(),
                )
                .unwrap(),
            ),
        ],
    )
    .unwrap();
    drop(reader);
    drop(store);
    NativeScmRepository::new(workspace.store_root())
        .with_store_identity(workspace.store_identity())
        .with_metadata_identity(workspace.metadata_identity())
        .with_store_id(before.worktree.store_id().clone())
        .apply_batch(&batch)
        .unwrap();
    view.id().clone()
}

struct HistoryFixture {
    _fixture: Fixture,
    workspace: NativeWorkspace,
    historical_view: RepositoryViewId,
    protected: Vec<String>,
    orphan: Chunk,
}

fn historical_states() -> HistoryFixture {
    let fixture = Fixture::new();
    let primary = fixture.primary();
    let secondary = fixture.secondary(&primary);
    let original = own(&secondary);
    let empty = Tree::new(vec![]).unwrap();
    let whole = Chunk::new(b"historical-only bytes".to_vec()).unwrap();
    let left = Chunk::new(b"historical-".to_vec()).unwrap();
    let right = Chunk::new(b"only bytes".to_vec()).unwrap();
    let one = FileManifest::from_chunks(ChunkingDescriptor::single(), std::slice::from_ref(&whole))
        .unwrap();
    let two = FileManifest::from_chunks(
        ChunkingDescriptor::deterministic_fixed(11).unwrap(),
        &[left.clone(), right.clone()],
    )
    .unwrap();
    assert_eq!(one.file_id(), two.file_id());
    let child = Tree::new(vec![TreeEntry::new(
        RepoPathComponent::parse("payload").unwrap(),
        TreeEntryTarget::file(one.file_id().clone()),
        false,
    )])
    .unwrap();
    let materialized = Tree::new(vec![TreeEntry::new(
        RepoPathComponent::parse("nested").unwrap(),
        TreeEntryTarget::tree(child.id().clone()),
        false,
    )])
    .unwrap();
    // This base is absent from every Layer head. Its Step and root Tree must
    // survive solely through the historical Worktree base dependency.
    let base_tree = Tree::new(vec![TreeEntry::new(
        RepoPathComponent::parse("base-only").unwrap(),
        TreeEntryTarget::file(one.file_id().clone()),
        false,
    )])
    .unwrap();
    let base = Step::new(
        vec![original.base_step_id().unwrap().clone()],
        base_tree.id().clone(),
    )
    .unwrap();
    let orphan = Chunk::new(b"unrelated admitted orphan".to_vec()).unwrap();
    let objects = vec![
        CanonicalObject::ChunkRaw(whole),
        CanonicalObject::ChunkRaw(left),
        CanonicalObject::ChunkRaw(right),
        CanonicalObject::FileManifest(one),
        CanonicalObject::FileManifest(two),
        CanonicalObject::Tree(child),
        CanonicalObject::Tree(materialized.clone()),
        CanonicalObject::Tree(base_tree),
        CanonicalObject::Step(base.clone()),
    ];
    let mut protected: Vec<_> = objects
        .iter()
        .map(|object| object.object_id().to_string())
        .collect();
    protected.push(empty.id().to_string());
    let historical_view = publish_state(
        &secondary,
        WorktreeViewState::new(
            secondary.worktree_id().clone(),
            original.active_layer_id().cloned(),
            Some(base.id().clone()),
            Some(materialized.id().clone()),
            WorktreeStatus::Stale,
        ),
        objects
            .into_iter()
            .chain([CanonicalObject::ChunkRaw(orphan.clone())])
            .collect(),
    );
    publish_state(&secondary, original, vec![]);
    HistoryFixture {
        _fixture: fixture,
        workspace: secondary,
        historical_view,
        protected,
        orphan,
    }
}

#[test]
fn historical_worktree_states_retain_empty_and_nonempty_closures_without_retaining_orphans() {
    let fixture = historical_states();
    let workspace = &fixture.workspace;
    let store = workspace.open_store().unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let space = workspace.state().unwrap().space.id().clone();
    let current = reader.current_repository_view(&space).unwrap().unwrap();
    assert_ne!(current.view_id(), Some(&fixture.historical_view));
    let empty = Tree::new(vec![]).unwrap();
    let states_of_the_empty_tree = workspace
        .operations(100)
        .unwrap()
        .iter()
        .filter(|operation| Some(operation.resulting_view_id()) != current.view_id())
        .filter_map(|operation| {
            reader
                .get_repository_view(operation.resulting_view_id())
                .unwrap()
        })
        .flat_map(|view| view.worktrees().to_vec())
        .filter(|state| state.materialized_tree_id() == Some(empty.id()))
        .count();
    assert!(
        states_of_the_empty_tree > 0,
        "empty Tree must occur in a retained, noncurrent Worktree state"
    );
    let connection =
        rusqlite::Connection::open(workspace.store_root().join("metadata/layrs.sqlite3")).unwrap();
    for id in &fixture.protected {
        let roots: u64 = connection
            .query_row(
                "SELECT count(*) FROM gc_roots WHERE object_id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            roots, 0,
            "historical dependency unexpectedly has a direct root: {id}"
        );
    }
    drop(connection);
    drop(reader);
    drop(store);
    let report = scm_v1::fsck_existing(workspace.store_root(), FsckOptions::default()).unwrap();
    assert!(report.is_clean(), "{:?}", report.findings);
    assert!(!report.is_truncated());
    assert_eq!(
        report.gc_reachability.unreachable_objects,
        vec![fixture.orphan.id().to_string()]
    );
    for id in fixture.protected {
        assert!(
            !report.gc_reachability.unreachable_objects.contains(&id),
            "{id}"
        );
    }
    assert_eq!(
        fs::read(workspace.checkout_root().unwrap().join("same.txt")).unwrap(),
        b"base\0bytes"
    );
}
