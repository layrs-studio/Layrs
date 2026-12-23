//! Private counted TLS service. It owns every credential, socket and filesystem path.
use super::*;
use crate::native_scm::remote::test_server::*;
use layrs_core::projection::PathSemantics;
use layrs_store_local::projection::{PartialStoreFamily, PartialStoreIdentity, SharedQuota};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

pub(super) fn path(value: &str) -> RepoPath {
    RepoPath::parse(value).unwrap()
}

pub(super) struct Server {
    pub base: SpaceBootstrap,
    pub step: Step,
    pub objects: BTreeMap<ObjectId, CanonicalObject>,
    pub caps: BTreeMap<String, DownloadCapability>,
    pub events: Vec<String>,
    pub access: Vec<ProjectionAccessRequest>,
    pub claims: Vec<FetchClaim>,
    pub gets: Vec<DownloadCapability>,
    pub denied: BTreeSet<RepoPath>,
    pub read_only: BTreeSet<RepoPath>,
    pub probe: Option<PathBuf>,
    pub advance_after_download: Option<PathBuf>,
    pub revoke_after_download: bool,
    pub corrupt_payload: bool,
    pub wrong_root: bool,
}
pub(super) struct Fixture {
    pub remote: NativeRemote,
    pub server: Arc<Mutex<Server>>,
    _service: TestServer,
    pub root: TempDir,
}
impl Fixture {
    pub fn new() -> Self {
        Self::with_excluded_bytes(b"exact offline bytes\n")
    }
    pub fn with_excluded_bytes(excluded: &[u8]) -> Self {
        let chunk = Chunk::new(b"exact offline bytes\n".to_vec()).unwrap();
        let manifest =
            FileManifest::from_chunks(ChunkingDescriptor::single(), std::slice::from_ref(&chunk))
                .unwrap();
        let excluded_chunk = Chunk::new(excluded.to_vec()).unwrap();
        let excluded_manifest = FileManifest::from_chunks(
            ChunkingDescriptor::single(),
            std::slice::from_ref(&excluded_chunk),
        )
        .unwrap();
        let tree = Tree::new(
            ["allowed.txt", "excluded.txt", "private.txt"]
                .into_iter()
                .map(|name| {
                    TreeEntry::new(
                        RepoPathComponent::parse(name).unwrap(),
                        TreeEntryTarget::file(if name == "excluded.txt" {
                            excluded_manifest.file_id().clone()
                        } else {
                            manifest.file_id().clone()
                        }),
                        false,
                    )
                })
                .collect(),
        )
        .unwrap();
        let step = Step::new(vec![], tree.id().clone()).unwrap();
        let view = view(
            &SpaceId::parse("space:demo").unwrap(),
            &LayerId::parse("layer:test").unwrap(),
            step.id(),
        );
        let mut base = bootstrap(&view, step.id());
        base["graphRootStepIds"] = json!([step.id()]);
        let base: SpaceBootstrap = serde_json::from_value(base).unwrap();
        base.validate_v3().unwrap();
        let objects = by_id([
            CanonicalObject::ChunkRaw(chunk),
            CanonicalObject::FileManifest(manifest),
            CanonicalObject::ChunkRaw(excluded_chunk),
            CanonicalObject::FileManifest(excluded_manifest),
            CanonicalObject::Tree(tree),
            CanonicalObject::Step(step.clone()),
        ])
        .collect();
        let server = Arc::new(Mutex::new(Server {
            base,
            step,
            objects,
            caps: BTreeMap::new(),
            events: vec![],
            access: vec![],
            claims: vec![],
            gets: vec![],
            denied: BTreeSet::from([path("private.txt")]),
            read_only: BTreeSet::new(),
            probe: None,
            advance_after_download: None,
            revoke_after_download: false,
            corrupt_payload: false,
            wrong_root: false,
        }));
        let service = {
            let server = server.clone();
            TestServer::start(false, move |request| {
                let mut state = server.lock().unwrap();
                if let Some(root) = &state.probe {
                    ProjectionStore::open(root)
                        .unwrap()
                        .state()
                        .expect("network must hold no Store lock");
                }
                state.events.push(request.path.clone());
                state.respond(request)
            })
        };
        Self {
            remote: service.remote("private-fixture"),
            server,
            _service: service,
            root: TempDir::new("offline-tls"),
        }
    }
    pub fn snapshot(&self) -> ProjectionSnapshot {
        let s = self.server.lock().unwrap();
        let CanonicalObject::Tree(tree) =
            &s.objects[&ObjectId::parse(s.step.root_tree_id().as_str()).unwrap()]
        else {
            panic!()
        };
        ProjectionSnapshot {
            schema_version: "layrs.projection-snapshot.v1".into(),
            base_step_id: s.step.id().clone(),
            base_root_tree_id: s.step.root_tree_id().clone(),
            observed_policy_set_id: s.base.current_policy_set_id.clone(),
            observed_authorization_epoch: s.base.authorization_epoch,
            path_semantics: PathSemantics::PortableWindows,
            entries: tree
                .entries()
                .iter()
                .map(|e| ProjectionEntry {
                    path: path(e.name().as_str()),
                    target: Some(e.target().clone()),
                    executable: false,
                    writable: !s.denied.contains(&path(e.name().as_str())),
                    state: if s.denied.contains(&path(e.name().as_str())) {
                        EntryState::Reserved
                    } else {
                        EntryState::Unavailable
                    },
                })
                .collect(),
        }
    }
    pub fn family(&self) -> PartialStoreFamily {
        let root = self.root.join(format!("family-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let s = self.server.lock().unwrap();
        PartialStoreFamily::create(
            root,
            PartialStoreIdentity {
                store_id: StoreId::parse(format!("store:{}", uuid::Uuid::new_v4())).unwrap(),
                space_id: s.base.space_id.clone(),
                origin: self.remote.origin().trim_end_matches('/').into(),
                principal_id: s.base.principal_id.to_string(),
            },
            SharedQuota {
                bytes: 16 * 1024 * 1024 * 1024,
            },
        )
        .unwrap()
    }
    pub fn store(&self) -> ProjectionStore {
        let root = self.root.join("checkout");
        std::fs::create_dir(&root).unwrap();
        let store = self
            .family()
            .create_worktree(
                &root,
                WorktreeId::parse("worktree:destination").unwrap(),
                self.snapshot(),
                ProjectionSelection::selected(
                    vec![path("allowed.txt")],
                    vec![],
                    PathSemantics::PortableWindows,
                )
                .unwrap(),
            )
            .unwrap();
        self.server.lock().unwrap().probe = Some(root);
        store
    }
    pub fn file_gets(&self) -> usize {
        self.server
            .lock()
            .unwrap()
            .gets
            .iter()
            .filter(|c| matches!(c.claim, FetchClaim::File { .. }))
            .count()
    }
}
impl Server {
    pub fn advance(&mut self, bytes: &[u8]) {
        let chunk = Chunk::new(bytes.to_vec()).unwrap();
        let manifest =
            FileManifest::from_chunks(ChunkingDescriptor::single(), std::slice::from_ref(&chunk))
                .unwrap();
        let CanonicalObject::Tree(old) =
            &self.objects[&ObjectId::parse(self.step.root_tree_id().as_str()).unwrap()]
        else {
            panic!()
        };
        let entries = old
            .entries()
            .iter()
            .map(|e| {
                if e.name().as_str() == "allowed.txt" {
                    TreeEntry::new(
                        e.name().clone(),
                        TreeEntryTarget::file(manifest.file_id().clone()),
                        false,
                    )
                } else {
                    e.clone()
                }
            })
            .collect();
        let tree = Tree::new(entries).unwrap();
        let step = Step::new(vec![self.step.id().clone()], tree.id().clone()).unwrap();
        move_head(&mut self.base, step.id());
        self.base.current_repository_view_generation += 1;
        self.objects.extend(by_id([
            CanonicalObject::ChunkRaw(chunk),
            CanonicalObject::FileManifest(manifest),
            CanonicalObject::Tree(tree),
            CanonicalObject::Step(step.clone()),
        ]));
        self.step = step;
    }
    fn descriptor(&self, id: &ObjectId) -> ObjectDescriptor {
        let (kind, bytes) = encode(&self.objects[id]).unwrap();
        ObjectDescriptor {
            kind,
            object_id: id.clone(),
            canonical_byte_len: bytes.len() as u64,
            encoded_byte_len: bytes.len() as u64,
            compression: Compression::Identity,
        }
    }
    fn respond(&mut self, request: &Request) -> Answer {
        let route = request.path.as_str();
        let body = request.body.as_slice();
        let value = if route.ends_with("/bootstrap") {
            if self
                .gets
                .iter()
                .any(|c| c.descriptor.kind == ObjectKind::Chunk)
            {
                if self.revoke_after_download {
                    self.base.authorization_epoch += 1;
                    self.revoke_after_download = false;
                }
                if let Some(root) = self.advance_after_download.take() {
                    let store = ProjectionStore::open(root).unwrap();
                    let state = store.state().unwrap();
                    store
                        .compare_and_swap(state.generation, &state.snapshot)
                        .unwrap();
                }
            }
            serde_json::to_value(&self.base).unwrap()
        } else if route == format!("/v3/spaces/{}/lenses", self.base.space_id) {
            // The current service exposes a Lens configuration even with no pins.
            json!({"revision":0,"pins":[],"associations":[],"availableCatalog":[]})
        } else if route.ends_with("/whoami") {
            json!({"principal_id": self.base.principal_id})
        } else if route.ends_with("/projection") {
            let request: ProjectionPageRequest = serde_json::from_slice(body).unwrap();
            assert_eq!(request.step_id, *self.step.id());
            let CanonicalObject::Tree(tree) =
                &self.objects[&ObjectId::parse(self.step.root_tree_id().as_str()).unwrap()]
            else {
                panic!()
            };
            let entries: Vec<_> = tree.entries().iter().map(|e| json!({"path":e.name().as_str(),"target":e.target(),"executable":false,"contentReadable":!self.denied.contains(&path(e.name().as_str())),"writable":!self.denied.contains(&path(e.name().as_str())) && !self.read_only.contains(&path(e.name().as_str()))})).collect();
            json!({"schemaVersion":"layrs.projection-page.v1","principalId":self.base.principal_id,"spaceId":self.base.space_id,"stepId":self.step.id(),"rootTreeId":self.step.root_tree_id(),"policySetId":self.base.current_policy_set_id,"authorizationEpoch":self.base.authorization_epoch,"offset":0,"nextCursor":null,"entries":entries})
        } else if route.ends_with("/projection/access") {
            let request: ProjectionAccessRequest = serde_json::from_slice(body).unwrap();
            assert_eq!(
                request.expected_policy_set_id,
                self.base.current_policy_set_id
            );
            assert_eq!(
                request.expected_authorization_epoch,
                self.base.authorization_epoch
            );
            self.access.push(request.clone());
            let CanonicalObject::Step(step) =
                &self.objects[&ObjectId::parse(request.step_id.as_str()).unwrap()]
            else {
                panic!()
            };
            let CanonicalObject::Tree(tree) =
                &self.objects[&ObjectId::parse(step.root_tree_id().as_str()).unwrap()]
            else {
                panic!()
            };
            let entries: Vec<_> = request.paths.iter().map(|p| {
                let e = tree.entries().iter().find(|e| e.name().as_str() == p.as_str());
                json!({"path":p, "target":e.map(|e|e.target()), "executable":false,"contentReadable":!self.denied.contains(p),"writable":!self.denied.contains(p) && !self.read_only.contains(p)})
            }).collect();
            let root = if self.wrong_root {
                Tree::new(vec![]).unwrap().id().clone()
            } else {
                step.root_tree_id().clone()
            };
            json!({"schemaVersion":"layrs.projection-access.v1","principalId":self.base.principal_id,"spaceId":self.base.space_id,"stepId":step.id(),"rootTreeId":root,"policySetId":self.base.current_policy_set_id,"authorizationEpoch":self.base.authorization_epoch,"entries":entries})
        } else if route.ends_with("/fetch-plans") {
            let plan = self.plan(serde_json::from_slice(body).unwrap(), &request.origin);
            serde_json::to_value(plan).unwrap()
        } else if route == "/v3/transfers/downloads" {
            let bearer = request.header("authorization");
            let cap = self.caps[bearer.unwrap().strip_prefix("Bearer ").unwrap()].clone();
            self.gets.push(cap.clone());
            let mut bytes = encode(&self.objects[&cap.descriptor.object_id]).unwrap().1;
            if self.corrupt_payload && cap.descriptor.kind == ObjectKind::Chunk {
                bytes[0] ^= 1;
            }
            return ok(bytes);
        } else {
            panic!("unexpected network route: {route}");
        };
        ok(serde_json::to_vec(&value).unwrap())
    }
    fn plan(&mut self, request: FetchPlanRequest, origin: &str) -> FetchPlanResponse {
        self.claims.extend(request.claims.clone());
        let plan_id = PlanId::parse(format!("plan:{}", self.claims.len())).unwrap();
        let mut plan = empty_plan(&self.base, &request, plan_id);
        for claim in request.claims {
            if matches!(&claim,FetchClaim::File { repo_path,.. } if self.denied.contains(repo_path))
            {
                plan.denied_claims.push(DeniedClaim {
                    claim,
                    code: DeniedClaimCode::PathDenied,
                });
                continue;
            }
            let descriptors = match &claim {
                FetchClaim::Object { object, .. } => vec![self.descriptor(&object.object_id)],
                FetchClaim::File { file_id, .. } => {
                    let m = manifest_of(&self.objects, file_id);
                    let d = self.descriptor(&ObjectId::parse(m.id().as_str()).unwrap());
                    let chunks: Vec<_> = m
                        .chunks()
                        .iter()
                        .map(|c| self.descriptor(&ObjectId::parse(c.chunk_id().as_str()).unwrap()))
                        .collect();
                    plan.file_manifest_selections.push(FileManifestSelection {
                        file_id: file_id.clone(),
                        file_manifest_id: m.id().clone(),
                        manifest_descriptor: d.clone(),
                        chunk_descriptors: chunks.clone(),
                    });
                    std::iter::once(d).chain(chunks).collect()
                }
                _ => panic!("unsupported fixture claim"),
            };
            for descriptor in descriptors {
                let token = format!("offline-fixture-download-token-{}", self.caps.len());
                let cap = capability(&plan, &claim, descriptor, &token, origin);
                self.caps.insert(token, cap.clone());
                plan.download_capabilities.push(cap);
            }
        }
        plan
    }
}
