//! Isolated HTTP contract fixture: any unexpected content route fails the test.
use super::*;
use crate::native_scm::remote::test_server::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

struct Fixture {
    state: Arc<Mutex<(Value, Value, Vec<String>)>>,
    remote: NativeRemote,
    _service: TestServer,
    root: TempDir,
}
fn id(n: u8) -> String {
    format!("blake3:{n:064x}")
}
fn path(value: &str) -> RepoPath {
    RepoPath::parse(value).unwrap()
}
impl Fixture {
    fn new() -> Self {
        let space = SpaceId::parse("space:demo").unwrap();
        let view = RepositoryView::new(space, vec![], vec![], vec![], vec![]).unwrap();
        let base = bootstrap(&view, &StepId::parse(id(1)).unwrap());
        let typed: SpaceBootstrap = serde_json::from_value(base.clone()).unwrap();
        typed.validate_v3().unwrap();
        let page = json!({"schemaVersion":"layrs.projection-page.v1","principalId":"principal:alexa",
        "spaceId":"space:demo","stepId":id(1),"rootTreeId":id(2),"policySetId":base["currentPolicySetId"],
        "authorizationEpoch":1,"offset":0,"nextCursor":null,"entries":[
            {"path":"excluded.txt","target":{"kind":"file","fileId":id(5)},"executable":false,"contentReadable":true,"writable":true},
            {"path":"private.txt","target":{"kind":"file","fileId":id(6)},"executable":false,"contentReadable":false,"writable":false}
        ]});
        let state = Arc::new(Mutex::new((base, page, vec![])));
        let service = {
            let state = state.clone();
            TestServer::start(false, move |request| {
                let mut state = state.lock().unwrap();
                state.2.push(request.path.clone());
                if request.path.ends_with("/bootstrap") {
                    ok(serde_json::to_vec(&state.0).unwrap())
                } else if request.path.ends_with("/projection") {
                    let page: Value = serde_json::from_slice(&request.body).unwrap();
                    assert_eq!(page["stepId"], state.1["stepId"]);
                    ok(serde_json::to_vec(&state.1).unwrap())
                } else {
                    refused("403 Forbidden", "unexpected_content_fetch")
                }
            })
        };
        Self {
            state,
            remote: service.remote("fixture"),
            _service: service,
            root: TempDir::new("selection-https"),
        }
    }
    fn clone_selected(&self) -> ProjectionStore {
        self.clone_selected_into(&self.root).unwrap()
    }
    fn clone_selected_into(&self, root: &Path) -> RemoteResult<ProjectionStore> {
        let selection = ProjectionSelection::selected(
            vec![path("private.txt")],
            vec![],
            PathSemantics::PortableWindows,
        )
        .unwrap();
        self.remote.clone_projection_selected_into(
            root,
            &SpaceId::parse("space:demo").unwrap(),
            &StepId::parse(id(1)).unwrap(),
            &selection,
        )
    }
    fn assert_no_content(&self) {
        let state = self.state.lock().unwrap();
        assert!(!state.2.is_empty());
        assert!(
            state
                .2
                .iter()
                .all(|p| p.ends_with("/bootstrap") || p.ends_with("/projection")),
            "{:?}",
            state.2
        );
    }
}

#[test]
fn selected_clone_and_receive_transfer_no_excluded_or_denied_content() {
    let fixture = Fixture::new();
    let store = fixture.clone_selected();
    let before = store.state().unwrap();
    assert_eq!(before.snapshot.entries[0].state, EntryState::Unavailable);
    assert!(before.snapshot.entries[0].writable);
    assert_eq!(before.snapshot.entries[1].state, EntryState::Reserved);
    assert!(!fixture.root.join("excluded.txt").exists());
    std::fs::write(fixture.root.join("excluded.txt"), b"unowned excluded bytes").unwrap();
    {
        let mut state = fixture.state.lock().unwrap();
        state.0["layers"][0]["headStepIds"] = json!([id(7)]);
        state.1["stepId"] = json!(id(7));
        state.1["rootTreeId"] = json!(id(8));
        state.1["entries"][0]["target"]["fileId"] = json!(id(9));
    }
    let after = fixture
        .remote
        .receive_projection(&store, &LayerId::parse("layer:test").unwrap())
        .unwrap();
    assert_eq!(after.snapshot.entries[0].state, EntryState::Unavailable);
    assert_eq!(
        after.snapshot.entries[0].target,
        Some(TreeEntryTarget::file(FileId::parse(id(9)).unwrap()))
    );
    assert_eq!(
        std::fs::read(fixture.root.join("excluded.txt")).unwrap(),
        b"unowned excluded bytes"
    );
    assert!(store
        .capture_patch(after.generation)
        .unwrap()
        .changes
        .is_empty());
    fixture.assert_no_content();
}

#[test]
fn an_interrupted_clone_is_kept_and_tells_how_to_finish() {
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.root.join(".layrs")).unwrap();
    let error = fixture.clone_selected_into(&fixture.root).err().unwrap();
    let error = error.to_string();
    assert!(
        error.contains("layrs partial resume-installation"),
        "{error}"
    );
    assert!(error.contains("another empty directory"), "{error}");
    assert!(fixture.root.join(".layrs").exists());
    assert!(fixture.state.lock().unwrap().2.is_empty());
    let other = TempDir::new("selection-again");
    fixture.clone_selected_into(&other).unwrap();
}

#[test]
fn empty_selection_clone_expansion_checks_current_authority_and_cas_without_transfers() {
    let fixture = Fixture::new();
    let store = fixture.clone_selected();
    let before = store.state().unwrap();
    let expanded = ProjectionSelection::selected(
        vec![path("future.txt"), path("private.txt")],
        vec![],
        PathSemantics::PortableWindows,
    )
    .unwrap();
    assert!(fixture
        .remote
        .expand_projection_selection(&store, before.generation + 1, &expanded)
        .is_err());
    {
        let mut state = fixture.state.lock().unwrap();
        state.0["authorizationEpoch"] = json!(2);
    }
    assert!(fixture
        .remote
        .expand_projection_selection(&store, before.generation, &expanded)
        .is_err());
    assert_eq!(store.state().unwrap(), before);
    fixture.state.lock().unwrap().0["authorizationEpoch"] = json!(1);
    let after = fixture
        .remote
        .expand_projection_selection(&store, before.generation, &expanded)
        .unwrap();
    assert_eq!(after.generation, before.generation + 1);
    assert_eq!(after.snapshot, before.snapshot);
    assert_eq!(store.state_with_selection().unwrap().1, expanded);
    fixture.assert_no_content();
}

#[test]
fn a_metadata_name_is_never_downloaded() {
    let fixture = Fixture::new();
    fixture.state.lock().unwrap().1["entries"][0]["path"] = json!(".g\u{200c}it/config");
    let space = SpaceId::parse("space:demo").unwrap();
    let step = StepId::parse(id(1)).unwrap();
    let clone = fixture
        .remote
        .clone_projection_into(&fixture.root, &space, &step);
    let refused = clone.err().unwrap().to_string();
    assert!(refused.contains("some disks open"), "{refused}");
    assert!(!fixture.root.join(".layrs").exists());
    fixture.assert_no_content();
}

#[test]
fn default_clone_still_attempts_authorized_content_and_failure_leaves_no_metadata() {
    let fixture = Fixture::new();
    assert!(fixture
        .remote
        .clone_projection_into(
            &fixture.root,
            &SpaceId::parse("space:demo").unwrap(),
            &StepId::parse(id(1)).unwrap()
        )
        .is_err());
    assert!(!fixture.root.join(".layrs").exists());
    assert!(fixture
        .state
        .lock()
        .unwrap()
        .2
        .iter()
        .any(|p| !p.ends_with("/bootstrap") && !p.ends_with("/projection")));
}
