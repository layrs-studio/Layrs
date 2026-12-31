//! What new Steps name, in one answer.
use super::*;
use crate::native_scm::remote::{
    closure::{named_steps, Walk},
    graph::Names,
};

/// How the service answers for whole Steps, right unless told otherwise.
#[derive(Default)]
pub(super) struct StepClosures {
    requests: Vec<StepClosureRequest>,
    objects_sent: usize,
    /// The connection ends after so many objects.
    cut_after: Option<usize>,
    left_out: Option<ObjectId>,
    added: Vec<CanonicalObject>,
    /// How the first answer makes the client wait.
    pause: Option<Pause>,
}
impl StepClosures {
    pub(super) fn answer(
        &mut self,
        objects: &BTreeMap<ObjectId, CanonicalObject>,
        request: &Request,
    ) -> Answer {
        request.pause.set(self.pause.take());
        let request: StepClosureRequest = serde_json::from_slice(&request.body).unwrap();
        let held = closure(objects, &request.held_step_ids);
        let mut sent = closure(objects, &request.wanted_step_ids);
        sent.retain(|id, _| !held.contains_key(id) && self.left_out.as_ref() != Some(id));
        let sent = self.added.iter().chain(sent.into_values());
        let received = request.received_objects;
        self.requests.push(request);

        let typed = |body| {
            let media_type = format!("Content-Type: {STEP_CLOSURE_MEDIA_TYPE}\r\n");
            ("200 OK", media_type, body)
        };
        let output = zstd::stream::write::Encoder::new(Vec::new(), 0).unwrap();
        let mut records = ClosureWriter::new(output, received);
        for (n, object) in sent.skip(received as usize).enumerate() {
            if self.cut_after == Some(n) {
                return typed(records.get_mut().get_ref().clone());
            }
            let (kind, bytes) = encode(object).unwrap();
            records.object(kind, &bytes).unwrap();
            records.get_mut().flush().unwrap();
            self.objects_sent += 1;
        }
        typed(records.end().unwrap().finish().unwrap())
    }
}
/// All that `steps` name, of what the server knows.
fn closure<'a>(
    objects: &'a BTreeMap<ObjectId, CanonicalObject>,
    steps: &[StepId],
) -> BTreeMap<ObjectId, &'a CanonicalObject> {
    let mut closure = BTreeMap::new();
    let mut pending: Vec<_> = steps.iter().map(|id| object_id(id.as_str())).collect();
    while let Some(id) = pending.pop() {
        let Some(object) = objects.get(&id) else {
            continue;
        };
        if closure.insert(id, object).is_none() {
            let named = Names::of(object).unwrap();
            pending.extend(named.objects.iter().map(|id| object_id(id.as_str())));
            for file in &named.files {
                let manifest = manifest_of(objects, file);
                pending.push(object_id(manifest.id().as_str()));
                let chunks = manifest.chunks().iter();
                pending.extend(chunks.map(|chunk| object_id(chunk.chunk_id().as_str())));
            }
        }
    }
    closure
}
fn object_id(id: &str) -> ObjectId {
    ObjectId::parse(id).unwrap()
}

/// The remote is two Steps ahead of a project of `steps` more captures.
fn ahead(steps: usize) -> Fixture {
    let (fixture, ()) = Fixture::after(|workspace| {
        let checkout = workspace.checkout_root().unwrap();
        for step in 0..steps {
            std::fs::write(checkout.join("a.bin"), format!("version {step}")).unwrap();
            workspace.capture().unwrap();
        }
    });
    fixture.advance_remote();
    fixture.bind();
    fixture.state.lock().unwrap().step_closures = Some(StepClosures::default());
    fixture
}
fn received(root: &Path) -> [Vec<u8>; 2] {
    ["delta.txt", "remote.txt"].map(|name| std::fs::read(root.join(name)).unwrap())
}
const RECEIVED: [&[u8]; 2] = [b"small delta", b"remote advance"];

#[test]
fn new_steps_arrive_in_one_answer_whatever_the_history() {
    for steps in [0, 12] {
        let fixture = ahead(steps);
        fixture.remote.receive(&fixture.workspace).unwrap();
        let root = fixture.workspace.checkout_root().unwrap();
        assert_eq!(received(&root), RECEIVED);
        let counts = fixture.counts();
        assert_eq!((counts.plans, counts.gets), (0, 0));
        // Two bootstraps at most, the answer and the Lenses.
        assert!(
            counts.requests.len() <= 4,
            "{} requests",
            counts.requests.len()
        );
        let state = fixture.state.lock().unwrap();
        let closures = state.step_closures.as_ref().unwrap();
        // Two Steps, their Trees, and two files of one chunk.
        assert_eq!((closures.requests.len(), closures.objects_sent), (1, 8));
    }
}

#[test]
fn a_clone_takes_one_answer() {
    let fixture = ahead(3);
    let target = fixture.root.directory("clone");
    let space = fixture.bootstrap().space_id;
    let clone = fixture.remote.clone_into(&target, &space, "Clone").unwrap();
    assert_eq!(received(&target), RECEIVED);
    assert_eq!((fixture.counts().plans, fixture.counts().gets), (0, 0));
    let audit = scm_v1::fsck_existing(clone.store_root(), scm_v1::FsckOptions::default()).unwrap();
    assert!(audit.is_clean(), "{:?}", audit.findings);
}

#[test]
fn a_clone_refuses_a_folder_filled_while_it_downloads() {
    let fixture = ahead(0);
    let target = fixture.root.directory("clone");
    let space = fixture.bootstrap().space_id;
    let file = target.join("another program's");
    let filled = file.clone();
    let mut state = fixture.state.lock().unwrap();
    state.step_closures.as_mut().unwrap().pause =
        Some(Box::new(move || std::fs::write(&filled, b"kept").unwrap()));
    drop(state);
    let error = fixture.remote.clone_into(&target, &space, "Clone");
    let error = error.err().unwrap().to_string();
    assert!(error.contains("changed during download"), "{error}");
    assert_eq!(std::fs::read(file).unwrap(), b"kept");
    assert!(!target.join(".layrs").exists());
}

#[test]
fn what_the_store_holds_takes_no_room_in_an_answer() {
    let fixture = ahead(3);
    let bootstrap = fixture.bootstrap();
    let receive = |filled| {
        let (remote, binding) = (&fixture.remote, &fixture.binding);
        let mut walk = Walk::new(remote, binding, &bootstrap, Some(&fixture.workspace)).unwrap();
        walk.graph.metadata_bytes = filled;
        walk.steps(named_steps(&bootstrap))
    };
    let new = receive(0).unwrap();
    let held = whole_graph(&fixture.workspace).objects;
    assert!(held.len() > new.objects.len());
    let mut state = fixture.state.lock().unwrap();
    state.step_closures.as_mut().unwrap().added = held.into_values().collect();
    drop(state);
    let graph = receive(MAX_TOTAL - new.metadata_bytes).unwrap();
    assert!(graph.objects.keys().eq(new.objects.keys()));
    assert!(receive(MAX_TOTAL - new.metadata_bytes + 1).is_err());
}

#[test]
fn an_answer_cut_short_goes_on_where_it_stopped() {
    let fixture = ahead(0);
    let cut_after = |objects| {
        let mut state = fixture.state.lock().unwrap();
        state.step_closures.as_mut().unwrap().cut_after = objects;
    };
    let before = fixture.workspace.state().unwrap().operation;
    cut_after(Some(0));
    fixture.state.lock().unwrap().deny_download = true;
    fixture.remote.receive(&fixture.workspace).unwrap_err();
    assert_eq!(fixture.workspace.state().unwrap().operation, before);
    cut_after(Some(3));
    fixture.remote.receive(&fixture.workspace).unwrap();
    let state = fixture.state.lock().unwrap();
    let requests = &state.step_closures.as_ref().unwrap().requests;
    let received = requests.iter().map(|request| request.received_objects);
    assert_eq!(received.collect::<Vec<_>>(), [0, 0, 0, 0, 0, 3, 6]);
}

#[test]
fn what_an_answer_never_brings_is_asked_object_by_object() {
    let fixture = ahead(0);
    let mut state = fixture.state.lock().unwrap();
    state.step_closures.as_mut().unwrap().cut_after = Some(0);
    drop(state);
    fixture.remote.receive(&fixture.workspace).unwrap();
    let root = fixture.workspace.checkout_root().unwrap();
    assert_eq!(received(&root), RECEIVED);
    assert!(!fixture.counts().claims.is_empty());
}

/// More Steps than a request names, each on one the others stand on too.
#[test]
fn an_answer_does_not_repeat_the_one_before() {
    let fixture = ahead(3);
    let bootstrap = fixture.bootstrap();
    let head = &bootstrap.graph_root_step_ids[0];
    let empty = Tree::new(vec![]).unwrap();
    let mut wanted = BTreeSet::new();
    let mut added = vec![CanonicalObject::Tree(empty.clone())];
    for n in 0..MAX_CLOSURE_STEP_IDS + 10 {
        let name = RepoPathComponent::parse(format!("folder-{n}")).unwrap();
        let folder = TreeEntryTarget::tree(empty.id().clone());
        let tree = Tree::new(vec![TreeEntry::new(name, folder, false)]).unwrap();
        let step = Step::new(vec![head.clone()], tree.id().clone()).unwrap();
        wanted.insert(step.id().clone());
        added.extend([CanonicalObject::Tree(tree), CanonicalObject::Step(step)]);
    }
    let all = {
        let mut state = fixture.state.lock().unwrap();
        state.objects.extend(by_id(added));
        closure(&state.objects, &Vec::from_iter(wanted.iter().cloned())).len()
    };
    let walk = Walk::new(&fixture.remote, &fixture.binding, &bootstrap, None).unwrap();
    walk.steps(wanted).unwrap();
    let state = fixture.state.lock().unwrap();
    let closures = state.step_closures.as_ref().unwrap();
    assert_eq!((closures.requests.len(), closures.objects_sent), (2, all));
}

#[test]
fn an_answer_may_outlast_the_timeout_but_not_a_silence() {
    let timeout = Duration::from_secs(1);
    let receive = |control: &NativeTransferControl, pause: Pause| {
        let fixture = ahead(0);
        let state = &fixture.state;
        state.lock().unwrap().step_closures.as_mut().unwrap().pause = Some(pause);
        let mut remote = fixture.remote.with_timeout(timeout).unwrap();
        remote.transfer = Some(control.clone());
        let start = std::time::Instant::now();
        let received = remote.receive(&fixture.workspace);
        let time = start.elapsed();
        let requests = state
            .lock()
            .unwrap()
            .step_closures
            .as_ref()
            .unwrap()
            .requests
            .len();
        (received, time, requests)
    };
    let slow = Box::new(move || std::thread::sleep(timeout * 2 / 5));
    let (received, time, requests) = receive(&NativeTransferControl::new(), slow);
    received.unwrap();
    assert!(time > timeout, "{time:?}");
    assert_eq!(requests, 1);

    let control = NativeTransferControl::new();
    let cancelled = control.clone();
    let silent = Box::new(move || {
        // The client reads the body when the user cancels.
        std::thread::sleep(timeout / 5);
        cancelled.request_cancel();
        std::thread::sleep(timeout * 3);
    });
    let (received, time, _) = receive(&control, silent);
    assert!(matches!(received, Err(NativeRemoteError::Cancelled)));
    assert!(time < timeout * 3, "{time:?}");
}

#[test]
fn an_answer_is_checked_against_what_the_steps_name() {
    let fixture = ahead(0);
    let head = fixture.bootstrap().graph_root_step_ids[0].clone();
    // The Tree of the new head is not there, but a Step nobody asked for, and
    // bytes that are not those of a chunk.
    let empty = Tree::new(vec![]).unwrap();
    let foreign = Step::new(vec![], empty.id().clone()).unwrap();
    let wrong = Chunk::new(b"remote advancE".to_vec()).unwrap();
    let missing = {
        let mut state = fixture.state.lock().unwrap();
        let CanonicalObject::Step(step) = &state.objects[&object_id(head.as_str())] else {
            panic!()
        };
        let missing = object_id(step.root_tree_id().as_str());
        let closures = state.step_closures.as_mut().unwrap();
        closures.left_out = Some(missing.clone());
        closures.added = vec![
            CanonicalObject::Step(foreign.clone()),
            CanonicalObject::Tree(empty.clone()),
            CanonicalObject::ChunkRaw(wrong.clone()),
        ];
        missing
    };
    let before = fixture.workspace.state().unwrap().operation;
    fixture.state.lock().unwrap().deny_download = true;
    fixture.remote.receive(&fixture.workspace).unwrap_err();
    assert_eq!(fixture.workspace.state().unwrap().operation, before);

    fixture.state.lock().unwrap().deny_download = false;
    fixture.reset_counts();
    fixture.remote.receive(&fixture.workspace).unwrap();
    let root = fixture.workspace.checkout_root().unwrap();
    assert_eq!(received(&root), RECEIVED);
    let claims = fixture.counts().claims;
    let [FetchClaim::Object { object, .. }] = claims.as_slice() else {
        panic!("{claims:?}")
    };
    assert_eq!(object.object_id, missing);
    let store = fixture.workspace.open_store().unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let space = fixture.bootstrap().space_id;
    for id in [
        StoreObjectId::Step(foreign.id().clone()),
        StoreObjectId::Tree(empty.id().clone()),
        StoreObjectId::ChunkRaw(wrong.id().clone()),
    ] {
        assert!(!reader.object_admitted_metadata(&id, &space).unwrap());
    }
}

/// Folders that place the same one twice, seventeen times over: more places
/// than a Step may have objects.
#[test]
fn what_an_answer_brings_is_followed_once_wherever_it_is_placed() {
    let fixture = ahead(0);
    let before = fixture.bootstrap().graph_root_step_ids[0].clone();
    let mut folder = Tree::new(vec![]).unwrap();
    for _ in 0..17 {
        let twice = ["left", "right"].map(|name| {
            let name = RepoPathComponent::parse(name).unwrap();
            TreeEntry::new(name, TreeEntryTarget::tree(folder.id().clone()), false)
        });
        let above = Tree::new(twice.to_vec()).unwrap();
        let mut state = fixture.state.lock().unwrap();
        state.objects.extend(by_id([CanonicalObject::Tree(folder)]));
        folder = above;
    }
    let folders = TreeEntryTarget::tree(folder.id().clone());
    {
        let mut state = fixture.state.lock().unwrap();
        state.objects.extend(by_id([CanonicalObject::Tree(folder)]));
    }
    fixture.add_to_remote("folders", folders);
    {
        // The next Step has them no more.
        let mut state = fixture.state.lock().unwrap();
        let CanonicalObject::Step(step) = &state.objects[&object_id(before.as_str())] else {
            panic!()
        };
        let head = state.bootstrap.graph_root_step_ids[0].clone();
        let step = Step::new(vec![head], step.root_tree_id().clone()).unwrap();
        move_head(&mut state.bootstrap, step.id());
        state.objects.extend(by_id([CanonicalObject::Step(step)]));
    }
    fixture.remote.receive(&fixture.workspace).unwrap();
    let root = fixture.workspace.checkout_root().unwrap();
    assert_eq!(received(&root), RECEIVED);
}

#[test]
fn a_publication_counts_what_a_clone_of_it_counts() {
    let fixture = ahead(3);
    let published = whole_graph(&fixture.workspace);
    let state = fixture.workspace.state().unwrap();
    let head = &state.view.layer_heads()[0].step_ids()[0];
    move_head(&mut fixture.state.lock().unwrap().bootstrap, head);
    let cloned = fixture.graph(false).unwrap();
    let count = |graph: &GraphObjects| {
        let chunks = graph.chunk_descriptors().len();
        (graph.objects.len(), chunks, graph.metadata_bytes)
    };
    assert_eq!(count(&published), count(&cloned));
}
