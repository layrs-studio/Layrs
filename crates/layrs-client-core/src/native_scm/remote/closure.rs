//! Downloads what a bootstrap names and this Store lacks: in one answer for
//! whole Steps, then object by object for what it left out.
use super::download::local::Admitted;
use super::graph::Names;
use super::*;
use std::io::{BufReader, ErrorKind};

/// The code a server answers with for a route it does not have.
const UNKNOWN_ROUTE: &str = "not_found";
/// Times an answer may be cut short without bringing anything.
const MAX_FAILURES: usize = 3;

/// The Steps `bootstrap` names itself. Every other one is above them, or named
/// by a Weave.
pub(super) fn named_steps(bootstrap: &SpaceBootstrap) -> BTreeSet<StepId> {
    let view = &bootstrap.current_repository_view.record;
    let heads = view.layer_heads().iter().flat_map(|heads| heads.step_ids());
    let markers = bootstrap.markers.iter().map(|m| m.record.target_step_id());
    let releases = bootstrap.releases.iter().map(|r| r.record.target_step_id());
    let roots = bootstrap.graph_root_step_ids.iter();
    let named = roots.chain(heads).chain(markers).chain(releases);
    named.cloned().collect()
}

/// What a Step places at a path, which is empty for its root Tree.
struct Placed {
    step: StepId,
    path: String,
    target: TreeEntryTarget,
}
impl Placed {
    fn child(&self, path: String, target: TreeEntryTarget) -> Self {
        Self {
            step: self.step.clone(),
            path,
            target,
        }
    }
    fn claim(&self) -> RemoteResult<FetchClaim> {
        let root = AuthorizationRoot::Step {
            step_id: self.step.clone(),
        };
        let (kind, id) = match &self.target {
            TreeEntryTarget::File { file_id } => {
                return Ok(FetchClaim::File {
                    file_id: file_id.clone(),
                    preferred_manifest_ids: vec![],
                    root,
                    repo_path: RepoPath::parse(self.path.as_str())?,
                })
            }
            TreeEntryTarget::Tree { tree_id } => (ObjectKind::Tree, tree_id.as_str()),
            TreeEntryTarget::Conflict { conflict_id } => {
                (ObjectKind::Conflict, conflict_id.as_str())
            }
            TreeEntryTarget::Symlink { symlink_id } => (ObjectKind::Symlink, symlink_id.as_str()),
            TreeEntryTarget::Tombstone { tombstone_id } => {
                (ObjectKind::Tombstone, tombstone_id.as_str())
            }
        };
        object_claim(kind, id, root, &self.path)
    }
}
/// The claim of an object at `path`, which is empty for what has none.
pub(super) fn object_claim(
    kind: ObjectKind,
    id: &str,
    root: AuthorizationRoot,
    path: &str,
) -> RemoteResult<FetchClaim> {
    Ok(FetchClaim::Object {
        object: ObjectReference {
            kind,
            object_id: ObjectId::parse(id)?,
        },
        root,
        repo_path: match path {
            "" => Nullable::null(),
            path => Nullable::some(RepoPath::parse(path)?),
        },
    })
}

impl NativeRemote {
    /// All that `bootstrap` names, without what `local` admits.
    pub(super) fn download_graph(
        &self,
        binding: &Binding,
        bootstrap: &SpaceBootstrap,
        local: Option<&NativeWorkspace>,
    ) -> RemoteResult<GraphObjects> {
        let mut walk = Walk::new(self, binding, bootstrap, local)?;
        let mut wanted = named_steps(bootstrap);
        wanted.extend(walk.weaves()?);
        walk.steps(wanted)
    }
    /// All that `step` and its history name.
    pub(super) fn download_step(
        &self,
        binding: &Binding,
        bootstrap: &SpaceBootstrap,
        step: &StepId,
    ) -> RemoteResult<GraphObjects> {
        let walk = Walk::new(self, binding, bootstrap, None)?;
        walk.steps(BTreeSet::from([step.clone()]))
    }
}

/// Follows what the wanted objects name. The Store admits an object with all
/// that it names: nothing is asked for beyond one it has.
pub(super) struct Walk<'a> {
    remote: &'a NativeRemote,
    binding: &'a Binding,
    bootstrap: &'a SpaceBootstrap,
    admitted: Option<Admitted<'a>>,
    pub(super) graph: GraphObjects,
    /// What the answers brought that was not looked up in the Store yet.
    received: Vec<StoreObjectId>,
    /// What was followed so far.
    met: Names,
    conflicts: BTreeSet<ConflictId>,
    /// The Files these Conflicts name.
    terms: Vec<Placed>,
}
impl<'a> Walk<'a> {
    pub(super) fn new(
        remote: &'a NativeRemote,
        binding: &'a Binding,
        bootstrap: &'a SpaceBootstrap,
        local: Option<&'a NativeWorkspace>,
    ) -> RemoteResult<Self> {
        receive::require_complete_access(bootstrap)?;
        Ok(Self {
            remote,
            binding,
            bootstrap,
            admitted: local.map(|workspace| Admitted {
                workspace,
                bootstrap,
            }),
            graph: GraphObjects::default(),
            received: Vec::new(),
            met: Names::default(),
            conflicts: BTreeSet::new(),
            terms: Vec::new(),
        })
    }

    /// What of `names` the Store admits.
    fn held(&self, names: &Names) -> RemoteResult<Names> {
        match self.admitted {
            Some(admitted) => admitted.held(names),
            None => Ok(Names::default()),
        }
    }
    fn missing_steps(&self, mut steps: BTreeSet<StepId>) -> RemoteResult<BTreeSet<StepId>> {
        let mut names = Names::default();
        names.add_steps(&steps);
        let held = self.held(&names)?.objects;
        steps.retain(|id| !held.contains(&StoreObjectId::Step(id.clone())));
        Ok(steps)
    }

    fn claim(
        &mut self,
        claims: impl IntoIterator<Item = RemoteResult<FetchClaim>>,
    ) -> RemoteResult<()> {
        let claims = claims.into_iter().collect::<RemoteResult<Vec<_>>>()?;
        let insert = |object| self.graph.insert(object);
        self.remote
            .fetch_visit_from_store(self.binding, &claims, self.admitted, insert)
    }

    /// Downloads the Weaves, and returns the Steps they name.
    fn weaves(&mut self) -> RemoteResult<Vec<StepId>> {
        let roots = self.bootstrap.product_roots.iter();
        let weaves = roots.filter(|root| matches!(root, ProductRoot::Weave { .. }));
        let mut names = Names::default();
        let weave = |id: &ObjectId| StoreObjectId::Product(id.clone());
        names.objects = weaves.clone().map(|root| weave(root.object_id())).collect();
        let held = self.held(&names)?.objects;
        let missing = weaves.filter(|root| !held.contains(&weave(root.object_id())));
        self.claim(missing.map(|product| {
            let root = AuthorizationRoot::Product {
                product: product.clone(),
            };
            object_claim(ObjectKind::Product, product.object_id().as_str(), root, "")
        }))?;
        let mut steps = Vec::new();
        for (id, object) in &self.graph.objects {
            if let CanonicalObject::Product(product) = object {
                steps.extend(product.envelope().dependencies().0.iter().cloned());
                self.met.objects.insert(id.clone());
            }
        }
        Ok(steps)
    }

    /// Ends with the graph of what the Store lacks of `wanted`, verified.
    pub(super) fn steps(mut self, wanted: BTreeSet<StepId>) -> RemoteResult<GraphObjects> {
        let wanted = self.missing_steps(wanted)?;
        if !wanted.is_empty() {
            let mut known = self.known_steps()?;
            let mut held = known.clone();
            known.truncate(MAX_CLOSURE_STEP_IDS / 2);
            let mut left = Vec::from_iter(wanted.iter().cloned());
            while !left.is_empty() {
                let mut asked = left.split_off(left.len().saturating_sub(MAX_CLOSURE_STEP_IDS));
                if !self.receive_closure(&asked, &held)? {
                    break;
                }
                // The next answer goes on from this one, whose history it
                // meets, and still from what the Store has.
                left.retain(|id| !self.graph.steps.contains_key(id));
                asked.truncate(MAX_CLOSURE_STEP_IDS - known.len());
                held = [known.as_slice(), &asked].concat();
            }
        }
        self.history(wanted)?;
        self.content()?;
        self.graph.retain(&self.met);
        // FileId is a reconstruction identity, not the manifest hash.
        let check = || self.remote.transfer_check();
        self.graph.verify_all_files(check)?;
        match self.admitted {
            Some(admitted) => {
                let store = admitted.workspace.open_store()?;
                let reader = NativeScmReader::new(&store)?;
                rename_validation::validate(&self.graph, Some(&reader), check)?;
            }
            None => rename_validation::validate(&self.graph, None, check)?,
        }
        Ok(self.graph)
    }

    /// Steps the Store admits and the server may know, as many as a request
    /// may name.
    fn known_steps(&self) -> RemoteResult<Vec<StepId>> {
        let Some(admitted) = self.admitted else {
            return Ok(vec![]);
        };
        let mut known = named_steps(self.bootstrap);
        known.extend(self.binding.observed.iter().flat_map(named_steps));
        let view = admitted.workspace.state()?.view;
        let heads = view.layer_heads().iter().flat_map(|heads| heads.step_ids());
        known.extend(heads.cloned());
        let missing = self.missing_steps(known.clone())?;
        let known = known.into_iter().filter(|id| !missing.contains(id));
        Ok(known.take(MAX_CLOSURE_STEP_IDS).collect())
    }

    /// Asks for all that `wanted` and their history name beyond the Steps
    /// `held`. An answer cut short goes on where it stopped. `false` from a
    /// server without this answer, or that cannot finish it: what is left is
    /// then asked object by object, which names the one it cannot give.
    fn receive_closure(&mut self, wanted: &[StepId], held: &[StepId]) -> RemoteResult<bool> {
        let mut request = StepClosureRequest {
            protocol: SyncV3Protocol::V3,
            message_type: StepClosureRequestType::Request,
            space_id: self.binding.space_id.clone(),
            authorization_epoch: self.bootstrap.authorization_epoch,
            wanted_step_ids: wanted.to_vec(),
            held_step_ids: held.to_vec(),
            received_objects: 0,
        };
        let mut failures = 0;
        loop {
            let before = request.received_objects;
            match self.read_closure(&mut request) {
                Err(NativeRemoteError::Service { status: 404, code }) if code == UNKNOWN_ROUTE => {
                    return Ok(false)
                }
                Err(NativeRemoteError::Transport) => {
                    self.remote.transfer_check()?;
                    failures = if request.received_objects > before {
                        0
                    } else {
                        failures + 1
                    };
                    if failures > MAX_FAILURES {
                        return Ok(false);
                    }
                }
                result => return result.map(|()| true),
            }
        }
    }

    fn read_closure(&mut self, request: &mut StepClosureRequest) -> RemoteResult<()> {
        self.remote.transfer_check()?;
        let path = format!("v3/spaces/{}/step-closures", request.space_id);
        // Its length is unknown: only a silence ends it, never its duration.
        let response = checked(
            self.remote
                .http
                .post(self.remote.url(&path)?)
                .bearer_auth(&self.remote.token)
                .json(request)
                .send()?,
        )?;
        let media_type = response.headers().get(reqwest::header::CONTENT_TYPE);
        if media_type.is_none_or(|value| value != STEP_CLOSURE_MEDIA_TYPE) {
            return Err(NativeRemoteError::Invalid("unknown step closure format"));
        }
        let records = BufReader::new(zstd::stream::read::Decoder::new(response)?);
        let mut records = ClosureReader::new(records, request.received_objects);
        loop {
            self.remote.transfer_check()?;
            match records.object(MAX_OBJECT) {
                Ok(Some((kind, bytes))) => self.insert_received(decode(kind, &bytes)?)?,
                Ok(None) => return Ok(()),
                // The connection ended or went silent. Anything else is an
                // answer that no request will make right.
                Err(error)
                    if error.kind() == ErrorKind::UnexpectedEof
                        || error.get_ref().is_some_and(|e| e.is::<reqwest::Error>()) =>
                {
                    return Err(NativeRemoteError::Transport)
                }
                Err(_) => return Err(NativeRemoteError::Invalid("invalid step closure")),
            }
            request.received_objects = records.objects();
        }
    }

    /// A server also sends what the held Steps name at another depth, as when a
    /// folder moves: it leaves a full graph, so that only what is new counts.
    /// This is safe here, where nothing of the graph was followed yet.
    fn insert_received(&mut self, object: CanonicalObject) -> RemoteResult<()> {
        let Some(admitted) = self.admitted else {
            return self.graph.insert(object);
        };
        let id = object.object_id();
        let received = &mut self.received;
        self.graph.insert_making_room(object, |graph| {
            graph.drop_held(std::mem::take(received), admitted)
        })?;
        self.received.push(id);
        Ok(())
    }

    /// Follows the Steps from `wanted` up to those the Store admits.
    fn history(&mut self, wanted: BTreeSet<StepId>) -> RemoteResult<()> {
        let mut pending = Vec::from_iter(wanted);
        while !pending.is_empty() {
            let mut missing = BTreeSet::new();
            while let Some(id) = pending.pop() {
                let Some(step) = self.graph.steps.get(&id) else {
                    missing.insert(id);
                    continue;
                };
                if self.met.objects.insert(StoreObjectId::Step(id)) {
                    pending.extend(step.parent_step_ids().iter().cloned());
                }
            }
            let missing = self.missing_steps(missing)?;
            // Each Step is its own root: a history may be deeper than the
            // server walks below one.
            self.claim(missing.iter().map(|id| {
                let root = AuthorizationRoot::Step {
                    step_id: id.clone(),
                };
                object_claim(ObjectKind::Step, id.as_str(), root, "")
            }))?;
            if missing.iter().any(|id| !self.graph.steps.contains_key(id)) {
                return Err(NativeRemoteError::Invalid("missing fetched Step"));
            }
            pending.extend(missing);
        }
        Ok(())
    }

    /// Follows what the Steps met place, once each: any of its places is good
    /// to claim it.
    fn content(&mut self) -> RemoteResult<()> {
        let steps = self.graph.steps.values().filter(|step| {
            let id = StoreObjectId::Step(step.id().clone());
            self.met.objects.contains(&id)
        });
        let mut pending: Vec<_> = steps
            .map(|step| Placed {
                step: step.id().clone(),
                path: String::new(),
                target: TreeEntryTarget::tree(step.root_tree_id().clone()),
            })
            .collect();
        let mut seen = Names::default();
        while !pending.is_empty() {
            let mut missing = Vec::new();
            while let Some(placed) = pending.pop() {
                if !seen.add(&placed.target) {
                    continue;
                }
                if self.graph.has(&placed.target) {
                    self.follow(&placed, &mut pending)?;
                } else {
                    missing.push(placed);
                }
            }
            let mut names = Names::default();
            for placed in &missing {
                names.add(&placed.target);
            }
            let held = self.held(&names)?;
            missing.retain(|placed| !held.contains(&placed.target));
            self.claim(missing.iter().map(Placed::claim))?;
            for placed in &missing {
                self.follow(placed, &mut pending)?;
            }
        }
        // Their bytes must rebuild the origins of a Conflict: those the Store
        // admits are read too.
        let terms = std::mem::take(&mut self.terms);
        let absent = terms.iter().filter(|term| !self.graph.has(&term.target));
        let claims: Vec<_> = absent.map(Placed::claim).collect();
        self.claim(claims)?;
        for term in &terms {
            self.met.add(&term.target);
        }
        let mut conflicts = self.conflicts.iter();
        conflicts.try_for_each(|id| self.graph.verify_conflict_payload(id))
    }

    /// Adds what `placed`, which the graph must have, names itself.
    fn follow(&mut self, placed: &Placed, pending: &mut Vec<Placed>) -> RemoteResult<()> {
        if !self.graph.has(&placed.target) {
            return Err(NativeRemoteError::Invalid("missing fetched object"));
        }
        self.met.add(&placed.target);
        match &placed.target {
            TreeEntryTarget::Tree { tree_id } => {
                let id = StoreObjectId::Tree(tree_id.clone());
                let Some(CanonicalObject::Tree(tree)) = self.graph.objects.get(&id) else {
                    unreachable!("the graph has it")
                };
                pending.extend(tree.entries().iter().rev().map(|entry| {
                    let name = entry.name().as_str();
                    let path = match placed.path.as_str() {
                        "" => name.to_owned(),
                        parent => format!("{parent}/{name}"),
                    };
                    placed.child(path, entry.target().clone())
                }));
            }
            TreeEntryTarget::Conflict { conflict_id } => {
                let id = StoreObjectId::Conflict(conflict_id.clone());
                let Some(CanonicalObject::Conflict(conflict)) = self.graph.objects.get(&id) else {
                    unreachable!("the graph has it")
                };
                let named = conflict_references(conflict)?;
                let term = |target| placed.child(placed.path.clone(), target);
                let files = named.files.into_iter().map(TreeEntryTarget::file);
                self.terms.extend(files.map(term));
                let trees = named.trees.into_iter().map(TreeEntryTarget::tree);
                let symlinks = named.symlinks.into_iter().map(TreeEntryTarget::symlink);
                pending.extend(trees.chain(symlinks).map(term));
                self.conflicts.insert(conflict_id.clone());
            }
            _ => (),
        }
        Ok(())
    }
}
