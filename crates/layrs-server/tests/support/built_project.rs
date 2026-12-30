//! A project built object by object, without a client's folder.
use super::*;
use layrs_weave::{
    graph_merge::{GraphMergeLimits, MergeMode, MergeObjects, ReceiptContext, plan_graph_merge},
    reconciliation::{FailureAction, FileMergePolicy},
};

pub struct Project<'a> {
    pub facade: &'a ProductionV3Facade,
    pub principal: &'a AuthenticatedPrincipal,
    pub space: SpaceId,
    objects: MergeObjects,
}

impl<'a> Project<'a> {
    pub async fn new(
        facade: &'a ProductionV3Facade,
        principal: &'a AuthenticatedPrincipal,
        slug: &str,
    ) -> Self {
        let space = facade.provision_space(principal, new_space("team", slug, "Project"));
        Self {
            facade,
            principal,
            space: space.await.unwrap().space_id,
            objects: MergeObjects::default(),
        }
    }

    pub async fn link(&mut self) -> TreeEntryTarget {
        let link = Symlink::new("target").unwrap();
        let record = serde_jcs::to_vec(&link).unwrap();
        self.store(ObjectKind::Symlink, link.id().as_str(), record)
            .await;
        let id = link.id().clone();
        self.objects.symlinks.insert(id.clone(), link);
        TreeEntryTarget::symlink(id)
    }

    async fn store(&self, kind: ObjectKind, id: &str, bytes: Vec<u8>) {
        let label = format!("large-{}", &id["blake3:".len()..]);
        upload(
            self.facade,
            self.principal,
            &self.space,
            kind,
            id,
            bytes,
            &label,
        )
        .await;
    }

    pub async fn file(&mut self, bytes: &[u8], chunk_bytes: usize) -> TreeEntryTarget {
        let chunks = bytes.chunks(chunk_bytes);
        let chunks: Vec<_> = chunks.map(|c| Chunk::new(c.to_vec()).unwrap()).collect();
        let recipe = ChunkingDescriptor::deterministic_fixed(chunk_bytes as u64).unwrap();
        let manifest = FileManifest::from_chunks(recipe, &chunks).unwrap();
        for (chunk, bytes) in chunks.iter().zip(bytes.chunks(chunk_bytes)) {
            self.store(ObjectKind::Chunk, chunk.id().as_str(), bytes.to_vec())
                .await;
        }
        let record = serde_jcs::to_vec(&manifest).unwrap();
        self.store(ObjectKind::FileManifest, manifest.id().as_str(), record)
            .await;
        let id = manifest.file_id().clone();
        self.objects.files.insert(id.clone(), bytes.to_vec());
        TreeEntryTarget::file(id)
    }

    pub async fn tree(&mut self, entries: Vec<(String, TreeEntryTarget)>) -> TreeEntryTarget {
        let entries = entries.into_iter().map(|(name, target)| {
            TreeEntry::new(RepoPathComponent::parse(name).unwrap(), target, false)
        });
        let tree = Tree::new(entries.collect()).unwrap();
        let record = serde_jcs::to_vec(&tree).unwrap();
        self.store(ObjectKind::Tree, tree.id().as_str(), record)
            .await;
        let id = tree.id().clone();
        self.objects.trees.insert(id.clone(), tree);
        TreeEntryTarget::tree(id)
    }

    /// A Step whose root holds `entries`.
    pub async fn step(&mut self, parents: &[&Step], entries: &[(&str, &TreeEntryTarget)]) -> Step {
        let entries = entries.iter();
        let entries = entries.map(|(name, target)| (String::from(*name), (*target).clone()));
        let root = self.tree(entries.collect()).await;
        let parents = parents.iter().map(|step| step.id().clone()).collect();
        let step = Step::new(parents, root.tree_id().unwrap().clone()).unwrap();
        self.objects.steps.insert(step.id().clone(), step.clone());
        step
    }

    /// Merges two Steps as a client does: the result, and its receipt.
    pub async fn merge(
        &mut self,
        base: &Step,
        source: &Step,
        target: &Step,
    ) -> (Step, ProductEnvelope) {
        let plan = plan_graph_merge(
            &self.objects,
            None,
            std::slice::from_ref(source.id()),
            std::slice::from_ref(target.id()),
            FileMergePolicy {
                unsupported: FailureAction::StructuralFallback,
                quota: FailureAction::Reject,
                limits: Default::default(),
            },
            GraphMergeLimits::default(),
            MergeMode::Structural,
        )
        .unwrap();
        for (id, conflict) in plan.conflicts() {
            let record = conflict.canonical_bytes().unwrap();
            self.store(ObjectKind::Conflict, id.as_str(), record).await;
        }
        for tree in plan.installation_bundle().unwrap().trees {
            if !self.objects.trees.contains_key(tree.id()) {
                let record = serde_jcs::to_vec(&tree).unwrap();
                self.store(ObjectKind::Tree, tree.id().as_str(), record)
                    .await;
                self.objects.trees.insert(tree.id().clone(), tree);
            }
        }
        let receipt = plan.accepted_receipt(ReceiptContext {
            space_id: self.space.clone(),
            operation_id: OperationId::parse("operation:large-merge").unwrap(),
            created_at: Timestamp::parse("2026-09-20T00:00:00Z").unwrap(),
            gate_snapshot_id: None,
        });
        let receipt = receipt.unwrap();
        let merged = plan.step().clone();
        self.objects
            .steps
            .insert(merged.id().clone(), merged.clone());
        let mut depends_on = [base, source, target, &merged].map(|step| step.id().clone());
        depends_on.sort();
        let weave = ProductEnvelope::Weave {
            product_id: WeaveLogicalId::parse(format!("weave:{}", receipt.weave_id)).unwrap(),
            product_object_id: receipt.weave_id.clone(),
            depends_on_step_ids: depends_on.into(),
            depends_on_product_ids: vec![],
            record: Box::new(receipt),
        };
        (merged, weave.identified().unwrap())
    }

    pub async fn publish(
        &self,
        base: &SpaceBootstrap,
        steps: Vec<Step>,
        products: Vec<ProductEnvelope>,
        key: &str,
        mode: LayerMutationMode,
    ) {
        let mut publication = request(base, steps.last().unwrap(), key, mode);
        publication.steps = steps;
        publication.products = products;
        publication.request_digest = publication.computed_request_digest().unwrap();
        let published = self.facade.transact(self.principal, publication).await;
        let published = published.unwrap();
        let receipt = published.receipt();
        assert_eq!(
            receipt.status,
            ReceiptStatus::Applied,
            "{key}: {:?}",
            receipt.rejections
        );
    }

    pub async fn bootstrap(&self) -> SpaceBootstrap {
        let bootstrap = self.facade.bootstrap(self.principal, &self.space);
        bootstrap.await.unwrap()
    }
}
