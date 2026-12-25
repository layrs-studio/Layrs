//! Uploads over a slow link, through plans that end, next to a compaction.
use super::*;
use crate::native_scm::remote::test_server::*;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Server {
    plans: usize,
    held: BTreeSet<ObjectId>,
    /// How many of these an earlier plan brought in.
    before: usize,
    /// The object each token of the last plan is for.
    granted: BTreeMap<String, ObjectId>,
}
impl Server {
    fn plan(&mut self, request: &Request) -> Answer {
        let plan: ObjectPlanRequest = serde_json::from_slice(&request.body).unwrap();
        self.plans += 1;
        self.before = self.held.len();
        let (present, missing): (Vec<_>, Vec<_>) = plan
            .objects
            .into_iter()
            .partition(|object| self.held.contains(&object.object_id));
        let plan_id = PlanId::parse(format!("plan:{}", self.plans)).unwrap();
        self.granted.clear();
        let capabilities = missing.iter().enumerate().map(|(n, descriptor)| {
            let token = format!("fixture-upload-capability-token-{}-{n}", self.plans);
            let id = descriptor.object_id.clone();
            self.granted.insert(token.clone(), id);
            UploadCapability {
                principal_id: PrincipalId::parse("principal:fixture").unwrap(),
                authorization_epoch: 1,
                space_id: plan.space_id.clone(),
                client_id: plan.client_id.clone(),
                request_id: plan.request_id.clone(),
                plan_id: plan_id.clone(),
                descriptor: descriptor.clone(),
                descriptor_digest: descriptor.object_id.clone(),
                method: UploadMethod::Put,
                upload_url: format!("{}v3/transfers/uploads", request.origin),
                token,
                expires_at: never(),
                max_canonical_byte_len: descriptor.canonical_byte_len,
                max_encoded_byte_len: descriptor.encoded_byte_len,
                compression: descriptor.compression,
            }
        });
        let response = ObjectPlanResponse {
            protocol: SyncV3Protocol::V3,
            message_type: ObjectPlanResponseType::Response,
            principal_id: PrincipalId::parse("principal:fixture").unwrap(),
            authorization_epoch: 1,
            space_id: plan.space_id.clone(),
            client_id: plan.client_id.clone(),
            request_id: plan.request_id.clone(),
            plan_id: plan_id.clone(),
            upload_capabilities: capabilities.collect(),
            present_objects: present,
            missing_objects: missing,
            expires_at: never(),
        };
        ok(serde_json::to_vec(&response).unwrap())
    }
}

/// Uploads `files` to a server that stores each object unless `upload` refuses.
fn upload_all(
    files: impl IntoIterator<Item = Vec<u8>>,
    timeout: Duration,
    mut upload: impl FnMut(&NativeWorkspace, &Server, &Request) -> Option<Answer> + Send + 'static,
) -> (RemoteResult<()>, Arc<Mutex<Server>>, usize) {
    let root = TempDir::new("publish");
    let checkout = root.directory("checkout");
    for (n, bytes) in files.into_iter().enumerate() {
        std::fs::write(checkout.join(format!("{n}.bin")), bytes).unwrap();
    }
    let workspace = NativeWorkspace::initialize(&checkout, "Publish").unwrap();
    let server = Arc::new(Mutex::new(Server::default()));
    let service = {
        let server = server.clone();
        let workspace = NativeWorkspace::open(&checkout).unwrap();
        TestServer::start(true, move |request| {
            let mut server = server.lock().unwrap();
            if request.path.ends_with("/object-plans") {
                return server.plan(request);
            }
            assert_eq!(request.path, "/v3/transfers/uploads");
            if let Some(refusal) = upload(&workspace, &server, request) {
                return refusal;
            }
            let token = request.header("authorization").unwrap();
            let id = server.granted[token.strip_prefix("Bearer ").unwrap()].clone();
            assert!(server.held.insert(id), "uploaded twice");
            ok(b"{}".to_vec())
        })
    };
    let remote = service.remote("fixture-bearer").with_timeout(timeout);
    let remote = remote.unwrap();
    let binding = remote.binding(&workspace).unwrap();
    let mut graph = whole_graph(&workspace);
    let phases = graph.uploads().unwrap();
    let sent = phases
        .iter()
        .try_for_each(|objects| remote.upload_missing(&binding, &workspace, &mut graph, objects));
    (sent, server, phases.iter().map(BTreeMap::len).sum())
}
fn small_files(count: usize) -> impl Iterator<Item = Vec<u8>> {
    (0..count).map(|n| format!("file {n}").into_bytes())
}
const SOON: Duration = Duration::from_secs(20);

#[test]
fn uploads_that_share_a_slow_link_end_within_the_timeout_of_one() {
    const MIB: usize = 1024 * 1024;
    let large = vec![(0..18 * MIB).map(|n| (n / MIB) as u8).collect()];
    let small = (0..20).map(|n| vec![n; 8 * 1024]).collect();
    // 16 of these chunks take 2.4 s together, or 3.2 s: more than one may.
    for (files, timeout, bytes_per_ms) in [(large, 1500, MIB / 150), (small, 2000, 40)] {
        let files: Vec<Vec<u8>> = files;
        let carry = move |_: &NativeWorkspace, _: &Server, request: &Request| {
            let ms = request.body.len() / bytes_per_ms;
            std::thread::sleep(Duration::from_millis(ms as u64));
            None
        };
        let (sent, server, objects) = upload_all(files, Duration::from_millis(timeout), carry);
        sent.unwrap();
        let server = server.lock().unwrap();
        assert_eq!((server.held.len(), server.plans), (objects, 3));
    }
}

#[test]
fn a_plan_that_ends_is_followed_by_one_for_the_objects_still_missing() {
    // Every fourth upload finds its plan ended, before or during its body.
    let ending = |_: &NativeWorkspace, server: &Server, _: &Request| {
        (server.held.len() - server.before >= 3).then(|| match server.plans % 2 {
            0 => refused("404 Not Found", "transfer_unavailable"),
            _ => refused("403 Forbidden", "forbidden"),
        })
    };
    let (sent, server, objects) = upload_all(small_files(20), SOON, ending);
    sent.unwrap();
    let server = server.lock().unwrap();
    assert_eq!(server.held.len(), objects);
    assert!(server.plans > objects / 3, "{} plans", server.plans);
}

#[test]
fn a_plan_that_brings_nothing_in_is_the_last_one() {
    for (status, code) in [
        ("404 Not Found", "transfer_unavailable"),
        ("403 Forbidden", "forbidden"),
    ] {
        let refuse =
            move |_: &NativeWorkspace, _: &Server, _: &Request| Some(refused(status, code));
        let (sent, server, _) = upload_all(small_files(20), SOON, refuse);
        let error = sent.unwrap_err();
        assert!(matches!(&error, NativeRemoteError::Service { code: found, .. } if found == code));
        let server = server.lock().unwrap();
        assert_eq!((server.held.len(), server.plans), (0, 2));
    }
}

#[test]
fn the_store_may_be_compacted_between_the_plans_of_a_publication() {
    let compact = |workspace: &NativeWorkspace, server: &Server, _: &Request| {
        if server.held.len() == 5 {
            let root = workspace.checkout_root().unwrap();
            let audit = NativeWorkspace::audit_worktree_store(root).unwrap();
            audit.compact_metadata().unwrap();
            scm_v1::maintain_explicit(workspace.store_root()).unwrap();
        }
        None
    };
    let (sent, server, objects) = upload_all(small_files(UPLOAD_BATCH + 20), SOON, compact);
    sent.unwrap();
    assert_eq!(server.lock().unwrap().held.len(), objects);
}
