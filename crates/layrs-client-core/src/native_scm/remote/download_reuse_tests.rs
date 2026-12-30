//! Counted HTTPS fixture: real plans, ranged responses and native admission.
use super::*;
use crate::native_scm::remote::test_server::*;
use layrs_store_local::scm_v1::checkout::CheckoutProjectionEntry;
use serde_json::json;
use std::sync::{Arc, Mutex};

#[path = "closure_tests.rs"]
mod closure_tests;

#[derive(Clone, Debug, Default)]
struct Counts {
    plans: usize,
    gets: usize,
    bytes: usize,
    claims: Vec<FetchClaim>,
    ranges: Vec<(usize, usize)>,
    download_events: Vec<(u16, DownloadCapability)>,
    plan_claims: Vec<(PlanId, Vec<FetchClaim>)>,
    /// The objects each plan was allowed, and named.
    plan_objects: Vec<(u16, usize)>,
    /// For each request, whether it was a plan of any length, and beside
    /// another request.
    requests: Vec<(bool, bool)>,
}
#[derive(Clone, Copy)]
enum RenewalDrift {
    None,
    Epoch,
    Closure,
}
struct Server {
    bootstrap: SpaceBootstrap,
    objects: BTreeMap<ObjectId, CanonicalObject>,
    caps: BTreeMap<String, DownloadCapability>,
    counts: Counts,
    deny_path: Option<String>,
    deny_download: bool,
    corrupt_download: bool,
    omit_capability: bool,
    page_claims: usize,
    snapshot_claims: usize,
    compression: Compression,
    accept_ranges: bool,
    cancel: Option<NativeTransferControl>,
    expiry_path: Option<String>,
    expired_plan: Option<PlanId>,
    expiry_rejected: bool,
    renewal_drift: RenewalDrift,
    receipt: Option<serde_json::Value>,
    /// A server may lack this answer.
    step_closures: Option<closure_tests::StepClosures>,
}
struct Fixture {
    workspace: NativeWorkspace,
    remote: NativeRemote,
    binding: Binding,
    state: Arc<Mutex<Server>>,
    _service: TestServer,
    root: TempDir,
}
impl Fixture {
    fn new() -> Self {
        Self::after(|_| ()).0
    }
    /// The remote is one Step ahead of the project that `prepare` leaves.
    fn after<T>(prepare: impl FnOnce(&NativeWorkspace) -> T) -> (Self, T) {
        let root = TempDir::new("transfer-reuse");
        let checkout = root.directory("checkout");
        for (name, byte) in [("a.bin", 1), ("b.bin", 2), ("c.bin", 3)] {
            std::fs::write(checkout.join(name), vec![byte; 32 * 1024]).unwrap();
        }
        let workspace = NativeWorkspace::initialize(&checkout, "Transfer reuse").unwrap();
        let prepared = prepare(&workspace);
        let source = workspace.state().unwrap();
        let mut graph = whole_graph(&workspace);
        let chunks = graph.chunk_descriptors();
        graph
            .hold(&workspace, chunks.iter().map(|(id, _)| id))
            .unwrap();
        let base = source.view.layer_heads()[0].step_ids()[0].clone();
        let base_step = graph.steps[&base].clone();
        let CanonicalObject::Tree(tree) =
            &graph.objects[&StoreObjectId::Tree(base_step.root_tree_id().clone())]
        else {
            panic!()
        };
        let mut entries = tree.entries().to_vec();
        let chunk = Chunk::new(b"small delta".to_vec()).unwrap();
        let manifest =
            FileManifest::from_chunks(ChunkingDescriptor::single(), std::slice::from_ref(&chunk))
                .unwrap();
        entries.push(TreeEntry::new(
            RepoPathComponent::parse("delta.txt").unwrap(),
            TreeEntryTarget::file(manifest.file_id().clone()),
            false,
        ));
        let tree = Tree::new(entries).unwrap();
        let step = Step::new(vec![base], tree.id().clone()).unwrap();
        graph.insert(CanonicalObject::ChunkRaw(chunk)).unwrap();
        graph
            .insert(CanonicalObject::FileManifest(manifest))
            .unwrap();
        graph.insert(CanonicalObject::Tree(tree)).unwrap();
        graph.insert(CanonicalObject::Step(step.clone())).unwrap();
        let view = view(source.space.id(), source.layers[0].id(), step.id());
        let mut bootstrap = example_bootstrap();
        bootstrap["spaceId"] = json!(source.space.id());
        bootstrap["currentPolicySet"]["record"]["spaceId"] = json!(source.space.id());
        bootstrap["currentRepositoryView"] = json!({"repositoryViewId": view.id(), "record": view});
        bootstrap["layers"] = json!([{"productObjectId": step.id(), "record": source.layers[0], "headStepIds": [step.id()]}]);
        bootstrap["graphRootStepIds"] = json!([step.id()]);
        let bootstrap: SpaceBootstrap = serde_json::from_value(bootstrap).unwrap();
        bootstrap.validate_v3().unwrap();
        let objects = by_id(graph.objects.values().cloned().chain(
            graph.chunk_descriptors().iter().map(|(id, _)| {
                let bytes = graph.read_chunk(id).unwrap();
                CanonicalObject::ChunkRaw(Chunk::new(bytes).unwrap())
            }),
        ))
        .collect();
        let state = Arc::new(Mutex::new(Server {
            bootstrap,
            objects,
            caps: BTreeMap::new(),
            counts: Counts::default(),
            deny_path: None,
            deny_download: false,
            corrupt_download: false,
            omit_capability: false,
            page_claims: usize::MAX,
            snapshot_claims: usize::MAX,
            compression: Compression::Identity,
            accept_ranges: true,
            cancel: None,
            expiry_path: None,
            expired_plan: None,
            expiry_rejected: false,
            renewal_drift: RenewalDrift::None,
            receipt: None,
            step_closures: None,
        }));
        let service = {
            let state = state.clone();
            // A cancelled client leaves before its response arrives.
            TestServer::start(true, move |request| state.lock().unwrap().respond(request))
        };
        let remote = service
            .remote("fixture-bearer")
            .with_download_cache(root.join("cache"));
        let binding = Binding {
            origin: service.origin.clone(),
            space_id: source.space.id().clone(),
            client_id: ClientId::parse("client:fixture").unwrap(),
            clone_pending: false,
            observed: None,
            pending: None,
            last_receipt: None,
        };
        let fixture = Self {
            workspace,
            remote,
            binding,
            state,
            _service: service,
            root,
        };
        (fixture, prepared)
    }
    fn bootstrap(&self) -> SpaceBootstrap {
        self.state.lock().unwrap().bootstrap.clone()
    }
    fn counts(&self) -> Counts {
        self.state.lock().unwrap().counts.clone()
    }
    fn reset_counts(&self) {
        self.state.lock().unwrap().counts = Counts::default();
    }
    fn graph(&self, reuse: bool) -> RemoteResult<GraphObjects> {
        self.remote.download_graph(
            &self.binding,
            &self.bootstrap(),
            reuse.then_some(&self.workspace),
        )
    }
    /// What `graph` and the Store place under the current head.
    fn checkout(&self, graph: &GraphObjects) -> Vec<CheckoutProjectionEntry> {
        let store = self.workspace.open_store().unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        let head = &self.bootstrap().graph_root_step_ids[0];
        graph.projection(head, Some(&reader)).unwrap()
    }
    fn admitted<'a>(&'a self, bootstrap: &'a SpaceBootstrap) -> Option<local::Admitted<'a>> {
        Some(local::Admitted {
            workspace: &self.workspace,
            bootstrap,
        })
    }
    fn bind(&self) {
        save_binding(&self.workspace, &self.binding).unwrap();
    }
    /// The head also places a File that ends with the chunk of `delta.txt`.
    fn share_remote_chunk(&self) {
        let chunks = [&b"x".repeat(64)[..], b"small delta"];
        let chunks = chunks.map(|bytes| Chunk::new(bytes.to_vec()).unwrap());
        let chunking = ChunkingDescriptor::deterministic_fixed(64).unwrap();
        let manifest = FileManifest::from_chunks(chunking, &chunks).unwrap();
        let file = TreeEntryTarget::file(manifest.file_id().clone());
        let mut state = self.state.lock().unwrap();
        state
            .objects
            .extend(by_id(chunks.map(CanonicalObject::ChunkRaw)));
        state
            .objects
            .extend(by_id([CanonicalObject::FileManifest(manifest)]));
        let id = ObjectId::parse(state.bootstrap.graph_root_step_ids[0].as_str()).unwrap();
        let CanonicalObject::Step(step) = &state.objects[&id] else {
            panic!()
        };
        let parents = step.parent_step_ids().to_vec();
        let CanonicalObject::Tree(tree) =
            &state.objects[&ObjectId::parse(step.root_tree_id().as_str()).unwrap()]
        else {
            panic!()
        };
        let mut entries = tree.entries().to_vec();
        entries.push(TreeEntry::new(
            RepoPathComponent::parse("delta2.txt").unwrap(),
            file,
            false,
        ));
        let tree = Tree::new(entries).unwrap();
        let step = Step::new(parents, tree.id().clone()).unwrap();
        move_head(&mut state.bootstrap, step.id());
        state.objects.extend(by_id([
            CanonicalObject::Tree(tree),
            CanonicalObject::Step(step),
        ]));
        state.expiry_path = Some("delta2.txt".into());
    }
    /// Publishes a descendant of the current head that adds `remote.txt`.
    fn advance_remote(&self) {
        let chunk = Chunk::new(b"remote advance".to_vec()).unwrap();
        let manifest =
            FileManifest::from_chunks(ChunkingDescriptor::single(), std::slice::from_ref(&chunk))
                .unwrap();
        let file = TreeEntryTarget::file(manifest.file_id().clone());
        self.state.lock().unwrap().objects.extend(by_id([
            CanonicalObject::ChunkRaw(chunk),
            CanonicalObject::FileManifest(manifest),
        ]));
        self.add_to_remote("remote.txt", file);
    }
    /// Publishes a descendant of the current head that adds `target`.
    fn add_to_remote(&self, name: &str, target: TreeEntryTarget) {
        let mut state = self.state.lock().unwrap();
        let head = state.bootstrap.graph_root_step_ids[0].clone();
        let CanonicalObject::Step(step) = &state.objects[&ObjectId::parse(head.as_str()).unwrap()]
        else {
            panic!()
        };
        let CanonicalObject::Tree(tree) =
            &state.objects[&ObjectId::parse(step.root_tree_id().as_str()).unwrap()]
        else {
            panic!()
        };
        let mut entries = tree.entries().to_vec();
        entries.push(TreeEntry::new(
            RepoPathComponent::parse(name).unwrap(),
            target,
            false,
        ));
        let tree = Tree::new(entries).unwrap();
        let step = Step::new(vec![head], tree.id().clone()).unwrap();
        move_head(&mut state.bootstrap, step.id());
        state.bootstrap.current_repository_view_generation += 1;
        state.objects.extend(by_id([
            CanonicalObject::Tree(tree),
            CanonicalObject::Step(step),
        ]));
    }
}
impl Server {
    fn respond(&mut self, request: &Request) -> Answer {
        let path = request.path.as_str();
        self.counts.requests.push((false, request.beside));
        if path.ends_with("/bootstrap") {
            ok(serde_json::to_vec(&self.bootstrap).unwrap())
        } else if path == "/v3/auth/whoami" {
            let whoami = json!({"principal_id": self.bootstrap.principal_id});
            ok(serde_json::to_vec(&whoami).unwrap())
        } else if path == format!("/v3/spaces/{}/lenses", self.bootstrap.space_id) {
            // Successful receive also refreshes the project Lens configuration.
            // These counters measure object transfers, not catalog requests.
            ok(br#"{"revision":0,"pins":[],"associations":[],"availableCatalog":[]}"#.to_vec())
        } else if path.ends_with("/transactions") {
            ok(serde_json::to_vec(self.receipt.as_ref().unwrap()).unwrap())
        } else if path.ends_with("/fetch-plans") {
            let plan: FetchPlanRequest = serde_json::from_slice(&request.body).unwrap();
            self.counts.requests.last_mut().unwrap().0 = plan.max_objects == 10_000;
            if plan.claims.len() > self.snapshot_claims {
                refused("413 Payload Too Large", "payload_too_large")
            } else {
                match self.plan(plan, &request.origin) {
                    Some(plan) => ok(serde_json::to_vec(&plan).unwrap()),
                    None => refused("413 Payload Too Large", "payload_too_large"),
                }
            }
        } else if path.ends_with("/step-closures") {
            match &mut self.step_closures {
                Some(closures) => closures.answer(&self.objects, request),
                None => refused("404 Not Found", "not_found"),
            }
        } else {
            assert_eq!(path, "/v3/transfers/downloads");
            self.download(request)
        }
    }
    fn download(&mut self, request: &Request) -> Answer {
        let bearer = request.header("authorization").unwrap();
        let cap = self.caps[bearer.strip_prefix("Bearer ").unwrap()].clone();
        self.counts.gets += 1;
        if let Some(control) = self.cancel.take() {
            control.request_cancel();
        }
        if cap.expires_at.as_str() == "2000-01-01T00:00:00Z" {
            self.expiry_rejected = true;
            self.counts.download_events.push((404, cap));
            return refused("404 Not Found", "transfer_unavailable");
        }
        if self.deny_download {
            self.counts.download_events.push((403, cap));
            return refused("403 Forbidden", "path_denied");
        }
        let bytes = self.encoded(&cap.descriptor.object_id);
        let (event, (status, extra, mut body)) = if let Some(range) = request.header("range") {
            let (start, end) = range
                .strip_prefix("bytes=")
                .unwrap()
                .split_once('-')
                .unwrap();
            let start: usize = start.parse().unwrap();
            let end: usize = end.parse().unwrap();
            self.counts.ranges.push((start, end));
            let extra = format!("Content-Range: bytes {start}-{end}/{}\r\n", bytes.len());
            let part = bytes[start..=end].to_vec();
            (206, ("206 Partial Content", extra, part))
        } else {
            (200, ok(bytes))
        };
        if self.corrupt_download {
            *body.last_mut().unwrap() ^= 1;
        }
        self.counts.bytes += body.len();
        self.counts.download_events.push((event, cap));
        (status, extra, body)
    }
    fn encoded(&self, id: &ObjectId) -> Vec<u8> {
        let bytes = encode(&self.objects[id]).unwrap().1;
        match self.compression {
            Compression::Identity => bytes,
            Compression::Zstd => zstd::stream::encode_all(bytes.as_slice(), 1).unwrap(),
        }
    }
    fn descriptor(&self, id: &ObjectId) -> ObjectDescriptor {
        let (kind, bytes) = encode(&self.objects[id]).unwrap();
        ObjectDescriptor {
            kind,
            object_id: id.clone(),
            canonical_byte_len: bytes.len() as u64,
            encoded_byte_len: self.encoded(id).len() as u64,
            compression: self.compression,
        }
    }
    /// `None`: the first claim alone names more objects than allowed.
    fn plan(&mut self, request: FetchPlanRequest, origin: &str) -> Option<FetchPlanResponse> {
        self.counts.plans += 1;
        self.counts.claims.extend(request.claims.clone());
        let plan_id = PlanId::parse(format!("plan:{}", self.counts.plans)).unwrap();
        self.counts
            .plan_claims
            .push((plan_id.clone(), request.claims.clone()));
        if self.expired_plan.is_none() && request.claims.iter().any(|claim| matches!(claim,
            FetchClaim::File { repo_path, .. } if Some(repo_path.as_str()) == self.expiry_path.as_deref())) {
            self.expired_plan = Some(plan_id.clone());
        }
        let mut plan = empty_plan(&self.bootstrap, &request, plan_id.clone());
        let most = usize::from(request.max_objects);
        let mut page_claims = self.page_claims;
        for (index, claim) in request.claims.iter().enumerate().take(page_claims) {
            if matches!(claim, FetchClaim::File { repo_path, .. } if self.deny_path.as_deref() == Some(repo_path.as_str()))
            {
                plan.denied_claims.push(DeniedClaim {
                    claim: claim.clone(),
                    code: DeniedClaimCode::PathDenied,
                });
                continue;
            }
            let descriptors = match claim {
                FetchClaim::Object { object, .. } => vec![self.descriptor(&object.object_id)],
                FetchClaim::File { file_id, .. } => {
                    let manifest = manifest_of(&self.objects, file_id);
                    let descriptor =
                        self.descriptor(&ObjectId::parse(manifest.id().as_str()).unwrap());
                    let mut chunks: Vec<_> = manifest
                        .chunks()
                        .iter()
                        .map(|c| self.descriptor(&ObjectId::parse(c.chunk_id().as_str()).unwrap()))
                        .collect();
                    chunks.sort_by(|a, b| a.object_id.cmp(&b.object_id));
                    chunks.dedup_by(|a, b| a.object_id == b.object_id);
                    plan.file_manifest_selections.push(FileManifestSelection {
                        file_id: file_id.clone(),
                        file_manifest_id: manifest.id().clone(),
                        manifest_descriptor: descriptor.clone(),
                        chunk_descriptors: chunks.clone(),
                    });
                    std::iter::once(descriptor).chain(chunks).collect()
                }
                _ => panic!("unsupported fixture claim"),
            };
            if plan.download_capabilities.len() + descriptors.len() > most {
                plan.file_manifest_selections.truncate(index);
                page_claims = index;
                break;
            }
            for descriptor in descriptors {
                let token = format!("fixture-download-capability-token-{}", self.caps.len());
                let mut caps = plan.download_capabilities.iter();
                let shared = caps.any(|other| other.descriptor == descriptor);
                let mut cap = capability(&plan, claim, descriptor, &token, origin);
                cap.accept_ranges = self.accept_ranges;
                if shared
                    && self.expired_plan.as_ref() == Some(&plan_id)
                    && matches!(claim,
                    FetchClaim::File { repo_path, .. } if Some(repo_path.as_str()) == self.expiry_path.as_deref())
                {
                    cap.expires_at = Timestamp::parse("2000-01-01T00:00:00Z").unwrap();
                }
                self.caps.insert(token, cap.clone());
                plan.download_capabilities.push(cap);
            }
        }
        let named = plan.download_capabilities.len();
        self.counts.plan_objects.push((request.max_objects, named));
        if page_claims == 0 && self.page_claims != 0 {
            return None;
        }
        if request.claims.len() > page_claims {
            plan.has_more = true;
            plan.next_page_cursor = Nullable::some(Cursor::parse("fixture-next-page").unwrap());
        }
        if self.omit_capability {
            plan.download_capabilities.pop();
        }
        if self.expiry_rejected {
            match self.renewal_drift {
                RenewalDrift::None => (),
                RenewalDrift::Epoch => {
                    plan.authorization_epoch += 1;
                    for cap in &mut plan.download_capabilities {
                        cap.authorization_epoch = plan.authorization_epoch;
                    }
                }
                RenewalDrift::Closure => {
                    // A well-formed but different descriptor/selection must
                    // fail exact renewal, before issuing another object GET.
                    let changed = plan.download_capabilities[0].descriptor.clone();
                    for cap in &mut plan.download_capabilities {
                        if cap.descriptor == changed {
                            cap.descriptor.canonical_byte_len += 1;
                            cap.descriptor.encoded_byte_len += 1;
                        }
                    }
                    for selection in &mut plan.file_manifest_selections {
                        for descriptor in std::iter::once(&mut selection.manifest_descriptor)
                            .chain(&mut selection.chunk_descriptors)
                        {
                            if *descriptor == changed {
                                descriptor.canonical_byte_len += 1;
                                descriptor.encoded_byte_len += 1;
                            }
                        }
                    }
                }
            }
            // Renewal must select by exact claim and descriptor, regardless
            // of order and equal descriptors under other paths.
            plan.download_capabilities.reverse();
            for cap in &plan.download_capabilities {
                self.caps.insert(cap.token.clone(), cap.clone());
            }
        }
        Some(plan)
    }
}

#[test]
fn admitted_small_delta_reuses_bytes_and_batches_exact_path_claims() {
    let fixture = Fixture::new();
    let cold = fixture.graph(false).unwrap();
    let cold_counts = fixture.counts();
    fixture.reset_counts();
    let warm = fixture.graph(true).unwrap();
    let warm_counts = fixture.counts();
    let checkout = fixture.checkout(&cold);
    assert_eq!(fixture.checkout(&warm), checkout);
    // Only the Step, the Tree, the manifest and the chunk this Store lacks are
    // named, authorized and requested, whole.
    assert_eq!(warm_counts.claims.len(), 3);
    let mut claims = warm_counts.claims.iter();
    assert!(claims.all(|claim| cold_counts.claims.contains(claim)));
    assert_eq!((warm_counts.gets, warm_counts.ranges.len()), (4, 4));
    let requested: usize = warm_counts.ranges.iter().map(|(a, b)| b - a + 1).sum();
    assert_eq!(warm_counts.bytes, requested);
    assert!(warm_counts.bytes < cold_counts.bytes / 4);
    assert!(warm_counts.download_events.iter().all(|(status, cap)| {
        let store = fixture.workspace.open_store().unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        let id = cap.descriptor.object_id.as_str();
        let id = match cap.descriptor.kind {
            ObjectKind::Step => StoreObjectId::Step(StepId::parse(id).unwrap()),
            ObjectKind::Tree => StoreObjectId::Tree(TreeId::parse(id).unwrap()),
            ObjectKind::Chunk => StoreObjectId::ChunkRaw(ChunkId::parse(id).unwrap()),
            _ => StoreObjectId::FileManifest(FileManifestId::parse(id).unwrap()),
        };
        *status == 206 && !reader.object_admitted_to_space(&id, &cap.space_id).unwrap()
    }));
    // Compare batching to the original single-claim transport with precisely
    // the same path/Step authorization work and resulting canonical closure.
    fixture.reset_counts();
    let mut sequential = GraphObjects::default();
    for claim in &cold_counts.claims {
        fixture
            .remote
            .fetch_visit(&fixture.binding, claim.clone(), |o| sequential.insert(o))
            .unwrap();
    }
    let before = fixture.counts();
    assert_eq!(fixture.checkout(&sequential), checkout);
    assert!(cold_counts.plans + cold_counts.gets < before.plans + before.gets);
    assert!(warm_counts.plans + warm_counts.gets < cold_counts.plans + cold_counts.gets);
    println!("small delta, same exact claims: sequential cold plans={} GETs={} object_bytes={}; batched cold plans={} GETs={} object_bytes={}; admitted reuse plans={} GETs={} object_bytes={}", before.plans,before.gets,before.bytes,cold_counts.plans,cold_counts.gets,cold_counts.bytes,warm_counts.plans,warm_counts.gets,warm_counts.bytes);
    fixture.bind();
    fixture.remote.receive(&fixture.workspace).unwrap();
    assert_eq!(
        std::fs::read(fixture.workspace.checkout_root().unwrap().join("delta.txt")).unwrap(),
        b"small delta"
    );
    let audit = scm_v1::fsck_existing(
        fixture.workspace.store_root(),
        scm_v1::FsckOptions::default(),
    )
    .unwrap();
    assert!(audit.is_clean(), "{:?}", audit.findings);
    assert!(!audit.is_truncated());
    // A file the Store already holds is not stored again in the form the
    // server holds.
    {
        let store = fixture.workspace.open_store().unwrap();
        let reader = scm_v1::NativeScmReader::new(&store).unwrap();
        for byte in [1_u8, 2, 3] {
            let file = layrs_core::scm::FileId::from_bytes(&vec![byte; 32 * 1024]);
            assert_eq!(
                reader.file_manifest_ids_metadata(&file).unwrap().len(),
                1,
                "{file}"
            );
        }
    }
    fixture.reset_counts();
    fixture.remote.receive(&fixture.workspace).unwrap();
    assert_eq!(fixture.counts().plans, 0);
    assert_eq!(fixture.counts().gets, 0);
}

#[test]
fn admitted_bytes_never_override_revocation_or_cancelled_receive() {
    let fixture = Fixture::new();
    fixture.bind();
    let before = fixture.workspace.state().unwrap();
    fixture.state.lock().unwrap().deny_download = true;
    assert!(fixture.remote.receive(&fixture.workspace).is_err());
    assert_eq!(
        fixture.workspace.state().unwrap().operation,
        before.operation
    );
    assert_eq!(fixture.counts().gets, 1);
    fixture.state.lock().unwrap().deny_download = false;
    // A path that is not granted refuses the whole, and so does an access that
    // no longer covers every path, whatever the Store holds.
    fixture.state.lock().unwrap().deny_path = Some("delta.txt".into());
    assert!(fixture.remote.receive(&fixture.workspace).is_err());
    fixture.state.lock().unwrap().deny_path = None;
    let restricted = json!({"schemaVersion": "layrs.content-access.v1", "mode": "restricted"});
    fixture.state.lock().unwrap().bootstrap.content_access =
        Some(serde_json::from_value(restricted).unwrap());
    assert!(matches!(
        fixture.remote.receive(&fixture.workspace),
        Err(NativeRemoteError::ContentRestricted)
    ));
    fixture.state.lock().unwrap().bootstrap.content_access = None;
    assert_eq!(
        fixture.workspace.state().unwrap().operation,
        before.operation
    );
    let control = NativeTransferControl::new();
    fixture.state.lock().unwrap().cancel = Some(control.clone());
    assert!(matches!(
        fixture
            .remote
            .receive_cancellable(&fixture.workspace, &control),
        Err(NativeRemoteError::Cancelled)
    ));
    assert_eq!(
        fixture.workspace.state().unwrap().operation,
        before.operation
    );
    assert!(!fixture
        .workspace
        .checkout_root()
        .unwrap()
        .join("delta.txt")
        .exists());
}

#[test]
fn equal_file_bytes_at_another_path_do_not_share_authorization() {
    let fixture = Fixture::new();
    let bootstrap = fixture.bootstrap();
    let step = &bootstrap.graph_root_step_ids[0];
    let root = AuthorizationRoot::Step {
        step_id: step.clone(),
    };
    let file = FileId::from_bytes(&vec![1; 32 * 1024]);
    let claim = |path: &str| FetchClaim::File {
        file_id: file.clone(),
        preferred_manifest_ids: vec![],
        root: root.clone(),
        repo_path: RepoPath::parse(path).unwrap(),
    };
    fixture.state.lock().unwrap().deny_path = Some("private.bin".into());
    let mut visits = 0;
    assert!(fixture
        .remote
        .fetch_visit_from_store(
            &fixture.binding,
            &[claim("a.bin"), claim("private.bin")],
            fixture.admitted(&bootstrap),
            |_| {
                visits += 1;
                Ok(())
            }
        )
        .is_err());
    assert_eq!(visits, 0);
    assert_eq!(fixture.counts().gets, 0);
    fixture.state.lock().unwrap().deny_path = None;
    fixture
        .remote
        .fetch_visit_from_store(
            &fixture.binding,
            &[claim("a.bin"), claim("private.bin")],
            fixture.admitted(&bootstrap),
            |_| {
                visits += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(visits, 4);
    assert_eq!(fixture.counts().claims.len(), 4);
    assert_eq!(fixture.counts().gets, 0);
}

#[test]
fn versions_of_one_path_share_the_objects_each_step_authorizes() {
    let fixture = Fixture::new();
    let base = fixture.workspace.state().unwrap().view.layer_heads()[0].step_ids()[0].clone();
    let head = fixture.bootstrap().graph_root_step_ids[0].clone();
    let claims = [base, head].map(|step_id| FetchClaim::File {
        file_id: FileId::from_bytes(&vec![1; 32 * 1024]),
        preferred_manifest_ids: vec![],
        root: AuthorizationRoot::Step { step_id },
        repo_path: RepoPath::parse("a.bin").unwrap(),
    });
    let mut visits = 0;
    let mut fetch = || {
        fixture
            .remote
            .fetch_visit_from_store(&fixture.binding, &claims, None, |_| {
                visits += 1;
                Ok(())
            })
    };
    fetch().unwrap();
    let counts = fixture.counts();
    assert_eq!((counts.claims.len(), counts.gets), (2, 2));
    fixture.state.lock().unwrap().deny_path = Some("a.bin".into());
    assert!(fetch().is_err());
    assert_eq!(visits, 2);
}

#[test]
fn paginated_batches_split_but_denied_or_incomplete_closures_never_succeed() {
    let fixture = Fixture::new();
    fixture.state.lock().unwrap().page_claims = 1;
    let graph = fixture.graph(false).unwrap();
    assert_eq!(fixture.checkout(&graph).len(), 4);
    fixture.state.lock().unwrap().page_claims = 0;
    assert!(fixture.graph(false).is_err());
    fixture.state.lock().unwrap().page_claims = usize::MAX;
    fixture.state.lock().unwrap().snapshot_claims = 1;
    fixture.graph(false).unwrap();
    fixture.state.lock().unwrap().snapshot_claims = 0;
    assert!(fixture.graph(false).is_err());
    fixture.state.lock().unwrap().snapshot_claims = usize::MAX;
    fixture.state.lock().unwrap().omit_capability = true;
    assert!(fixture.graph(false).is_err());
}

#[test]
fn a_plan_asked_for_beside_others_is_bounded_and_a_longer_one_goes_alone() {
    let fixture = Fixture::new();
    let bootstrap = fixture.bootstrap();
    let parts: Vec<_> = (0..150).map(|n| Chunk::new(vec![n; 16]).unwrap()).collect();
    let chunking = ChunkingDescriptor::deterministic_fixed(16).unwrap();
    let large = FileManifest::from_chunks(chunking, &parts).unwrap();
    let parts = parts.into_iter().map(CanonicalObject::ChunkRaw);
    let objects = by_id(parts.chain([CanonicalObject::FileManifest(large.clone())]));
    fixture.state.lock().unwrap().objects.extend(objects);
    let claim = |file_id: &FileId, step_id: &StepId, path: &str| FetchClaim::File {
        file_id: file_id.clone(),
        preferred_manifest_ids: vec![],
        root: AuthorizationRoot::Step {
            step_id: step_id.clone(),
        },
        repo_path: RepoPath::parse(path).unwrap(),
    };
    let base = &fixture.workspace.state().unwrap().view.layer_heads()[0].step_ids()[0].clone();
    let head = &bootstrap.graph_root_step_ids[0];
    let small = FileId::from_bytes(&vec![1; 32 * 1024]);
    // A batch with a large file, seven of small files, then a large file alone.
    let mut claims = vec![claim(large.file_id(), base, "large.bin")];
    claims.extend((1..8 * 32).map(|n| claim(&small, head, &format!("{n:03}.bin"))));
    claims.push(claim(large.file_id(), head, "large.bin"));
    let mut visits = 0;
    let visit = |_| {
        visits += 1;
        Ok(())
    };
    let admitted = fixture.admitted(&bootstrap);
    fixture
        .remote
        .fetch_visit_from_store(&fixture.binding, &claims, admitted, visit)
        .unwrap();
    assert_eq!(visits, 255 * 2 + 151);
    let Counts {
        plan_objects: plans,
        requests,
        ..
    } = fixture.counts();
    let (alone, beside): (Vec<_>, Vec<_>) = plans.iter().partition(|(most, _)| *most == 10_000);
    assert_eq!(alone, [(10_000, 31 * 2 + 151), (10_000, 151)]);
    assert_eq!(beside.len(), 9);
    assert!(beside
        .iter()
        .all(|(most, named)| *named <= 128 && *most == 128));
    assert!(requests.iter().any(|(_, beside)| *beside));
    assert!(!requests.contains(&(true, true)));
    assert!(!requests.windows(2).any(|two| two[0].0 && two[1].1));
}

#[test]
fn compressed_or_nonranged_objects_are_downloaded_whole_or_read_in_the_store() {
    let fixture = Fixture::new();
    for (compression, ranges) in [(Compression::Identity, false), (Compression::Zstd, true)] {
        fixture.state.lock().unwrap().compression = compression;
        fixture.state.lock().unwrap().accept_ranges = ranges;
        fixture.reset_counts();
        let cold = fixture.graph(false).unwrap();
        let before = fixture.counts();
        fixture.reset_counts();
        let warm = fixture.graph(true).unwrap();
        let after = fixture.counts();
        let whole = |counts: &Counts| -> u64 {
            let events = counts.download_events.iter();
            events.map(|(_, cap)| cap.descriptor.encoded_byte_len).sum()
        };
        assert_eq!(
            (before.bytes as u64, after.bytes as u64),
            (whole(&before), whole(&after))
        );
        assert_eq!(after.gets, 4);
        assert!(before.gets > after.gets);
        assert_eq!(fixture.checkout(&warm), fixture.checkout(&cold));
    }
}

#[test]
fn complete_resume_prefix_still_requires_fresh_authorized_final_byte() {
    let fixture = Fixture::new();
    let claim = FetchClaim::Object {
        object: ObjectReference {
            kind: ObjectKind::Step,
            object_id: ObjectId::parse(fixture.bootstrap().graph_root_step_ids[0].as_str())
                .unwrap(),
        },
        root: AuthorizationRoot::Step {
            step_id: fixture.bootstrap().graph_root_step_ids[0].clone(),
        },
        repo_path: Nullable::null(),
    };
    let plan = fixture
        .remote
        .fetch_plan(&fixture.binding, &claim, Duration::from_secs(5))
        .unwrap();
    let cap = &plan.download_capabilities[0];
    let mut spool = temporary_file().unwrap();
    let mut resume = fixture
        .remote
        .resume_download(cap, &mut spool)
        .unwrap()
        .unwrap();
    let bytes = fixture
        .state
        .lock()
        .unwrap()
        .encoded(&cap.descriptor.object_id);
    spool.write_all(&bytes).unwrap();
    resume.save(&mut spool, bytes.len() as u64).unwrap();
    drop(resume);
    drop(spool);
    fixture.state.lock().unwrap().deny_download = true;
    assert!(fixture
        .remote
        .download_object(cap, |_| panic!("denial must not renew"))
        .is_err());
    fixture.state.lock().unwrap().deny_download = false;
    fixture.reset_counts();
    fixture
        .remote
        .download_object(cap, |_| panic!("unexpired capability"))
        .unwrap();
    assert_eq!(fixture.counts().bytes, 1);
    assert_eq!(fixture.counts().gets, 1);
}

#[test]
fn local_bytes_require_same_space_admission_and_exact_descriptor() {
    let fixture = Fixture::new();
    let claim = FetchClaim::File {
        file_id: FileId::from_bytes(&vec![1; 32 * 1024]),
        preferred_manifest_ids: vec![],
        root: AuthorizationRoot::Step {
            step_id: fixture.bootstrap().graph_root_step_ids[0].clone(),
        },
        repo_path: RepoPath::parse("a.bin").unwrap(),
    };
    let plan = fixture
        .remote
        .fetch_plan(&fixture.binding, &claim, Duration::from_secs(5))
        .unwrap();
    let cap = plan
        .download_capabilities
        .iter()
        .find(|cap| cap.descriptor.kind == ObjectKind::Chunk)
        .unwrap();
    let bootstrap = fixture.bootstrap();
    let admitted = fixture.admitted(&bootstrap).unwrap();
    let read = |cap| admitted.read(&plan, std::slice::from_ref(cap));
    assert!(read(cap).unwrap()[0].is_some());
    // Neither another epoch or principal, nor a capability that has ended.
    for change in 0..3 {
        let (mut other, mut cap) = (plan.clone(), cap.clone());
        match change {
            0 => other.authorization_epoch += 1,
            1 => other.principal_id = PrincipalId::parse("principal:other").unwrap(),
            _ => cap.expires_at = Timestamp::parse("2000-01-01T00:00:00Z").unwrap(),
        }
        assert!(admitted.read(&other, &[cap]).unwrap()[0].is_none());
    }
    let mut foreign = cap.clone();
    foreign.space_id = SpaceId::parse("space:other").unwrap();
    assert!(read(&foreign).unwrap()[0].is_none());
    let mut incorrect = cap.clone();
    incorrect.descriptor.canonical_byte_len += 1;
    assert!(read(&incorrect).is_err());
    assert_eq!(fixture.counts().gets, 0);
}

#[test]
fn local_corruption_and_changed_final_byte_fail_without_admission() {
    // A folder that only an older Step has: the project works without it.
    let bytes = vec![7; 40 * 1024];
    let (fixture, folder) = Fixture::after(|workspace| {
        let folder = workspace.checkout_root().unwrap().join("old");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("x.bin"), &bytes).unwrap();
        workspace.capture().unwrap();
        let state = workspace.state().unwrap();
        let graph = whole_graph(workspace);
        let step = &graph.steps[&state.view.layer_heads()[0].step_ids()[0]];
        let CanonicalObject::Tree(root) =
            &graph.objects[&StoreObjectId::Tree(step.root_tree_id().clone())]
        else {
            panic!()
        };
        std::fs::remove_dir_all(&folder).unwrap();
        workspace.capture().unwrap();
        let folder = root.entry_named("old").unwrap().target().tree_id();
        folder.unwrap().clone()
    });
    fixture.bind();
    fixture.add_to_remote("again", TreeEntryTarget::tree(folder.clone()));
    let before = fixture.workspace.state().unwrap().operation;
    let root = fixture.workspace.checkout_root().unwrap();
    let refused = |what: &str| {
        let error = fixture.remote.receive(&fixture.workspace).expect_err(what);
        assert_eq!(fixture.workspace.state().unwrap().operation, before);
        assert!(!root.join("delta.txt").exists() && !root.join("again").exists());
        error.to_string()
    };
    // The user is told which object, and what to do about it.
    let explained = |object: &str, error: String| {
        for expected in [
            &format!("own copy of object {object}"),
            "`layrs doctor`",
            "clone the project again",
        ] {
            assert!(error.contains(expected), "{expected}: {error}");
        }
    };
    fixture.state.lock().unwrap().corrupt_download = true;
    refused("download");
    fixture.state.lock().unwrap().corrupt_download = false;
    let whole = Chunk::whole(bytes.clone()).unwrap();
    let file = FileId::from_bytes(&bytes);
    for (stored, named) in [
        (StoreObjectId::ChunkRaw(whole.id().clone()), file.as_str()),
        // Small records share a block: another one may be read first.
        (StoreObjectId::Tree(folder), "blake3:"),
    ] {
        let location = {
            let store = fixture.workspace.open_store().unwrap();
            let cas = scm_v1::cas::NativeCas::open(&store).unwrap();
            cas.locate(&stored).unwrap().unwrap()
        };
        location.flip_stored_byte().unwrap();
        explained(named, refused(&format!("corrupt {stored}")));
        location.flip_stored_byte().unwrap();
    }
    fixture.remote.receive(&fixture.workspace).unwrap();
    assert_eq!(std::fs::read(root.join("again/x.bin")).unwrap(), bytes);
}

#[test]
fn secondary_receive_preserves_foreign_operation_and_checkout() {
    let fixture = Fixture::new();
    let initial = fixture.workspace.state().unwrap();
    let path = fixture.root.join("secondary");
    std::fs::create_dir(&path).unwrap();
    let secondary = fixture
        .workspace
        .create_worktree(
            &path,
            initial.layers[0].id(),
            &initial.view.layer_heads()[0].step_ids()[0],
        )
        .unwrap();
    std::fs::write(
        fixture
            .workspace
            .checkout_root()
            .unwrap()
            .join("primary.txt"),
        b"private primary",
    )
    .unwrap();
    fixture.workspace.capture().unwrap();
    let primary = fixture.workspace.state().unwrap();
    let before = secondary.state().unwrap();
    save_binding(&secondary, &fixture.binding).unwrap();
    fixture
        .remote
        .receive_cancellable(&secondary, &NativeTransferControl::new())
        .unwrap();
    let after = secondary.state().unwrap();
    assert_eq!(
        after.operation.parent_operation_ids(),
        &[before.operation.id().clone()]
    );
    assert_eq!(
        fixture.workspace.state().unwrap().operation,
        primary.operation
    );
    assert_eq!(
        std::fs::read(path.join("delta.txt")).unwrap(),
        b"small delta"
    );
    assert!(!path.join("primary.txt").exists());
    assert!(!fixture
        .workspace
        .checkout_root()
        .unwrap()
        .join("delta.txt")
        .exists());
    let store = fixture.workspace.open_store().unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let heads = reader.operation_heads(initial.space.id()).unwrap();
    assert!(heads.contains(primary.operation.id()));
    assert!(heads.contains(after.operation.id()));
    assert!(!heads.contains(before.operation.id()));
}

#[test]
fn midway_batch_expiry_renews_equal_descriptors_under_exact_path_authority() {
    let fixture = Fixture::new();
    fixture.share_remote_chunk();
    fixture.bind();
    fixture
        .remote
        .receive_cancellable(&fixture.workspace, &NativeTransferControl::new())
        .unwrap();
    let counts = fixture.counts();
    let failures: Vec<_> = counts
        .download_events
        .iter()
        .enumerate()
        .filter(|(_, (status, _))| *status == 404)
        .collect();
    assert_eq!(failures.len(), 1);
    let (index, (_, expired)) = failures[0];
    assert!(counts.download_events[..index]
        .iter()
        .any(|(status, cap)| *status == 206
            && cap.plan_id == expired.plan_id
            && cap.descriptor == expired.descriptor
            && cap.claim != expired.claim));
    let (status, renewed) = &counts.download_events[index + 1];
    assert_eq!(*status, 206);
    assert_eq!(renewed.claim, expired.claim);
    assert_eq!(renewed.claim_digest, expired.claim_digest);
    assert_eq!(renewed.descriptor, expired.descriptor);
    assert_eq!(renewed.principal_id, expired.principal_id);
    assert_eq!(renewed.authorization_epoch, expired.authorization_epoch);
    assert_ne!(renewed.plan_id, expired.plan_id);
    let original = counts
        .plan_claims
        .iter()
        .find(|(id, _)| id == &expired.plan_id)
        .unwrap();
    let replacement = counts
        .plan_claims
        .iter()
        .find(|(id, _)| id == &renewed.plan_id)
        .unwrap();
    assert_eq!(original.1, replacement.1);
    assert!(counts.download_events[index + 1..]
        .iter()
        .filter(|(_, cap)| cap.plan_id == renewed.plan_id)
        .all(|(status, _)| *status == 206));
    let root = fixture.workspace.checkout_root().unwrap();
    assert_eq!(
        std::fs::read(root.join("delta2.txt")).unwrap(),
        [&b"x".repeat(64)[..], b"small delta"].concat()
    );
    assert_eq!(
        std::fs::read(root.join("delta.txt")).unwrap(),
        b"small delta"
    );
}

#[test]
fn midway_batch_renewal_authority_or_closure_drift_never_advances_operation() {
    for drift in [RenewalDrift::Epoch, RenewalDrift::Closure] {
        let fixture = Fixture::new();
        fixture.share_remote_chunk();
        fixture.bind();
        fixture.state.lock().unwrap().renewal_drift = drift;
        let before = fixture.workspace.state().unwrap();
        let error = fixture
            .remote
            .receive_cancellable(&fixture.workspace, &NativeTransferControl::new())
            .unwrap_err();
        assert!(
            matches!(
                error,
                NativeRemoteError::Invalid("download renewal changed authority or object closure")
            ),
            "{error}"
        );
        let counts = fixture.counts();
        let (last_status, expired) = counts.download_events.last().unwrap();
        assert_eq!(*last_status, 404);
        assert!(counts
            .download_events
            .iter()
            .any(|(status, cap)| *status == 206 && cap.plan_id == expired.plan_id));
        let after = fixture.workspace.state().unwrap();
        assert_eq!(after.operation, before.operation);
        assert_eq!(after.view, before.view);
        let root = fixture.workspace.checkout_root().unwrap();
        assert!(!root.join("delta2.txt").exists());
        assert!(!root.join("delta.txt").exists());
        let store = fixture.workspace.open_store().unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        assert!(!reader
            .object_admitted_to_space(
                &StoreObjectId::Step(fixture.bootstrap().graph_root_step_ids[0].clone()),
                before.space.id()
            )
            .unwrap());
    }
}

#[test]
fn integration_applied_on_an_unobserved_view_records_the_fetched_view() {
    let fixture = Fixture::new();
    let observed = fixture.bootstrap();
    let space = observed.space_id.clone();
    let heads = vec![LayerHeadSet::new(
        observed.layers[0].record.id().clone(),
        observed.graph_root_step_ids.clone(),
    )
    .unwrap()];
    let marker = |name: &str| MarkerId::parse(format!("marker:{name}")).unwrap();
    let proposed = RepositoryView::new(
        space.clone(),
        heads.clone(),
        vec![marker("proposed")],
        vec![],
        vec![],
    )
    .unwrap();
    // Another client added a Marker after this client's observation.
    let concurrent = RepositoryView::new(
        space.clone(),
        heads.clone(),
        vec![marker("concurrent")],
        vec![],
        vec![],
    )
    .unwrap();
    let resulting = RepositoryView::new(
        space.clone(),
        heads,
        vec![marker("concurrent"), marker("proposed")],
        vec![],
        vec![],
    )
    .unwrap();
    let request = SyncTransactionRequest {
        protocol: SyncV3Protocol::V3,
        message_type: TransactionRequestType::Request,
        space_id: space.clone(),
        client_id: fixture.binding.client_id.clone(),
        idempotency_key: IdempotencyKey::parse("fixture-integrate").unwrap(),
        request_digest: ObjectId::parse(format!("blake3:{}", "5".repeat(64))).unwrap(),
        known_event_cursor: Some(observed.watermark_cursor.clone()),
        steps: vec![],
        observations: vec![],
        products: vec![],
        view_mutation: Some(RepositoryViewMutation {
            mutation_id: MutationId::parse("mutation:fixture-integrate").unwrap(),
            expected_current_view_id: observed.current_repository_view.repository_view_id.clone(),
            expected_generation: observed.current_repository_view_generation,
            proposed_view: ProposedRepositoryView::Inline {
                view: proposed.clone(),
            },
            layer_mutations: vec![LayerMutationIntent {
                layer_id: observed.layers[0].record.id().clone(),
                mode: LayerMutationMode::Integrate,
                decision_product_object_id: None,
            }],
            expected_policy_version_object_ids: vec![],
        }),
        policy_root_mutation: None,
    };
    let step = observed.graph_root_step_ids.clone();
    let mut receipt: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/contracts/sync-v3/examples/receipt.json"
    )))
    .unwrap();
    receipt["spaceId"] = json!(space);
    receipt["clientId"] = json!(request.client_id);
    receipt["idempotencyKey"] = json!(request.idempotency_key);
    receipt["requestDigest"] = json!(request.request_digest);
    receipt["acceptedRepositoryViewIds"] = json!([proposed.id()]);
    receipt["eventCursor"] = json!("cursor-after-integrate");
    receipt["viewResult"] = json!({
        "mutationId": "mutation:fixture-integrate",
        "outcome": "integrated",
        "oldRepositoryViewId": concurrent.id(),
        "proposedRepositoryViewId": proposed.id(),
        "newRepositoryViewId": resulting.id(),
        "oldGeneration": observed.current_repository_view_generation + 1,
        "newGeneration": observed.current_repository_view_generation + 2,
        "layerResults": [{
            "layerId": observed.layers[0].record.id(),
            "mode": "integrate",
            "previousHeads": step,
            "proposedHeads": step,
            "resultingHeads": step,
            "divergenceCreated": false,
            "decisionProductObjectId": null
        }],
        "eventId": null
    });
    {
        let mut state = fixture.state.lock().unwrap();
        state.receipt = Some(receipt);
        state.objects.insert(
            ObjectId::parse(resulting.id().as_str()).unwrap(),
            CanonicalObject::RepositoryView(resulting.clone()),
        );
    }
    let mut binding = fixture.binding.clone();
    binding.observed = Some(observed.clone());
    binding.pending = Some(request);
    fixture
        .remote
        .finish_publication(&fixture.workspace, &mut binding)
        .unwrap();
    let saved = fixture.remote.binding(&fixture.workspace).unwrap();
    let recorded = saved.observed.unwrap();
    assert!(saved.pending.is_none());
    assert_eq!(recorded.current_repository_view.record, resulting);
    assert_eq!(
        recorded.current_repository_view_generation,
        observed.current_repository_view_generation + 2
    );
}

#[test]
fn publication_under_another_account_is_refused_before_it_is_recorded() {
    let mut fixture = Fixture::new();
    // The last receive ran under another account than the current credential.
    let mut observed = fixture.bootstrap();
    observed.principal_id = PrincipalId::parse("principal:previous").unwrap();
    fixture.binding.observed = Some(observed);
    fixture.bind();
    let error = fixture
        .remote
        .publish(&fixture.workspace, LayerMutationMode::Advance)
        .unwrap_err();
    assert!(
        matches!(error, NativeRemoteError::Invalid(message) if message.contains("account changed"))
    );
    assert!(fixture
        .remote
        .binding(&fixture.workspace)
        .unwrap()
        .pending
        .is_none());
}

#[test]
fn clone_interrupted_after_its_receive_resumes_after_a_remote_advance() {
    let fixture = Fixture::new();
    // Each clone is interrupted after its receive was admitted, before the
    // clone was recorded as finished.
    let interrupted = |name: &str| {
        let target = fixture.root.join(name);
        std::fs::create_dir(&target).unwrap();
        let clone = fixture
            .remote
            .clone_into(&target, &fixture.bootstrap().space_id, name)
            .unwrap();
        let mut binding = fixture.remote.binding(&clone).unwrap();
        binding.clone_pending = true;
        save_binding(&clone, &binding).unwrap();
        (target, clone)
    };
    let (ordinary, ordinary_clone) = interrupted("ordinary");
    let (cancellable, cancellable_clone) = interrupted("cancellable");
    let (edited, edited_clone) = interrupted("edited");
    std::fs::write(edited.join("local.txt"), b"local edit").unwrap();
    fixture.advance_remote();
    fixture.remote.receive(&ordinary_clone).unwrap();
    fixture
        .remote
        .receive_cancellable(&cancellable_clone, &NativeTransferControl::new())
        .unwrap();
    for (target, clone) in [
        (&ordinary, &ordinary_clone),
        (&cancellable, &cancellable_clone),
    ] {
        assert!(!fixture.remote.binding(clone).unwrap().clone_pending);
        assert_eq!(
            std::fs::read(target.join("remote.txt")).unwrap(),
            b"remote advance"
        );
    }
    // A local edit is not the admitted receive: the clone stays pending.
    assert!(matches!(
        fixture.remote.receive(&edited_clone),
        Err(NativeRemoteError::Invalid(
            "interrupted clone has acquired local changes"
        ))
    ));
    assert!(fixture.remote.binding(&edited_clone).unwrap().clone_pending);
    assert!(!edited.join("remote.txt").exists());
}
