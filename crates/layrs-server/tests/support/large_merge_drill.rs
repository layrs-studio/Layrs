//! What a client accepts to merge, the server admits: a rename Conflict between
//! large projects, and a head that joins many branches.
use super::*;
use layrs_weave::{
    graph_merge::{GraphMergeLimits, MergeMode, MergeObjects, ReceiptContext, plan_graph_merge},
    reconciliation::{FailureAction, FileMergePolicy},
};

/// Two folders of this many entries, one per side: more than a receipt's paths.
const ENTRIES: usize = 50_001;
/// More than the times that 64 can double.
const BRANCHES: usize = 60;
const FOLDERS: usize = 200;
const MERGES: usize = 10;

struct Project<'a> {
    facade: &'a ProductionV3Facade,
    principal: &'a AuthenticatedPrincipal,
    space: SpaceId,
    objects: MergeObjects,
}

impl<'a> Project<'a> {
    async fn new(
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

    async fn link(&mut self) -> TreeEntryTarget {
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

    async fn file(&mut self, bytes: &[u8]) -> TreeEntryTarget {
        let chunk = Chunk::new(bytes.to_vec()).unwrap();
        let chunks = std::slice::from_ref(&chunk);
        let manifest = FileManifest::from_chunks(ChunkingDescriptor::single(), chunks).unwrap();
        self.store(ObjectKind::Chunk, chunk.id().as_str(), bytes.to_vec())
            .await;
        let record = serde_jcs::to_vec(&manifest).unwrap();
        self.store(ObjectKind::FileManifest, manifest.id().as_str(), record)
            .await;
        let id = manifest.file_id().clone();
        self.objects.files.insert(id.clone(), bytes.to_vec());
        TreeEntryTarget::file(id)
    }

    async fn tree(&mut self, entries: Vec<(String, TreeEntryTarget)>) -> TreeEntryTarget {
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
    async fn step(&mut self, parents: &[&Step], entries: &[(&str, &TreeEntryTarget)]) -> Step {
        let entries = entries.iter();
        let entries = entries.map(|(name, target)| (String::from(*name), (*target).clone()));
        let root = self.tree(entries.collect()).await;
        let parents = parents.iter().map(|step| step.id().clone()).collect();
        let step = Step::new(parents, root.tree_id().unwrap().clone()).unwrap();
        self.objects.steps.insert(step.id().clone(), step.clone());
        step
    }

    /// Merges two Steps as a client does: the result, and its receipt.
    async fn merge(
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

    async fn publish(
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

    async fn bootstrap(&self) -> SpaceBootstrap {
        let bootstrap = self.facade.bootstrap(self.principal, &self.space);
        bootstrap.await.unwrap()
    }
}

pub async fn rename_conflict(facade: &ProductionV3Facade, principal: &AuthenticatedPrincipal) {
    let mut project = Project::new(facade, principal, "large-merge").await;
    let start = project.bootstrap().await;
    let link = project.link().await;
    let names = |count| (0..count).map(|n| format!("{n:05}"));
    let link = |name| (name, link.clone());
    let large = project.tree(names(ENTRIES).map(link).collect()).await;
    let larger = project.tree(names(ENTRIES + 1).map(link).collect()).await;
    let file = project.file(b"before").await;
    let before = project.tree(vec![("file".into(), file)]).await;
    let file = project.file(b"after").await;
    let after = project.tree(vec![("file".into(), file)]).await;
    let base = project
        .step(&[], &[("large", &large), ("old", &before)])
        .await;
    let renamed = project
        .step(&[&base], &[("large", &large), ("new", &before)])
        .await;
    let changed = project
        .step(&[&base], &[("large", &larger), ("old", &after)])
        .await;
    let (merged, weave) = project.merge(&base, &renamed, &changed).await;
    let ProductEnvelope::Weave { record, .. } = &weave else {
        unreachable!()
    };
    assert_eq!(record.outcome, WeaveOutcome::Conflicted);
    let steps = vec![base, renamed, changed, merged];
    let products = vec![weave];
    project
        .publish(
            &start,
            steps,
            products,
            "rename",
            LayerMutationMode::Advance,
        )
        .await;
}

pub async fn many_branches(facade: &ProductionV3Facade, principal: &AuthenticatedPrincipal) {
    let mut project = Project::new(facade, principal, "many-branches").await;
    let start = project.bootstrap().await;
    let link = project.link().await;
    let base = project.step(&[], &[("base", &link)]).await;
    let mut steps = vec![base.clone()];
    for n in 0..BRANCHES {
        let entry = (&*format!("branch-{n}"), &link);
        steps.push(project.step(&[&base], &[entry]).await);
    }
    let branches: Vec<_> = steps[1..].iter().collect();
    steps.push(project.step(&branches, &[("joined", &link)]).await);
    project
        .publish(&start, steps, vec![], "join", LayerMutationMode::Advance)
        .await;
    // Written before the join was received: the server relates the two heads.
    let other = project.step(&[&base], &[("other", &link)]).await;
    project
        .publish(
            &start,
            vec![other],
            vec![],
            "other",
            LayerMutationMode::Integrate,
        )
        .await;
    assert_eq!(project.bootstrap().await.layers[0].head_step_ids.len(), 2);
}

/// A merge is checked against its result, which the transaction read already.
pub async fn many_merges(
    pool: &sqlx::PgPool,
    facade: &ProductionV3Facade,
    principal: &AuthenticatedPrincipal,
) {
    let mut project = Project::new(facade, principal, "many-merges").await;
    let start = project.bootstrap().await;
    let link = project.link().await;
    let mut folders = vec![];
    for n in 0..FOLDERS {
        let entry = (format!("entry-{n}"), link.clone());
        folders.push((format!("{n}"), project.tree(vec![entry]).await));
    }
    let large = project.tree(folders).await;
    let mut entries = vec![(String::from("large"), &large)];
    let mut steps = vec![project.step(&[], &[("large", &large)]).await];
    let mut products = vec![];
    for n in 0..MERGES {
        let base = steps.last().unwrap().clone();
        let [left, right] = ["left", "right"].map(|side| (format!("{side}-{n}"), &link));
        let with = |more: &[&(String, &'_ TreeEntryTarget)]| -> Vec<(String, TreeEntryTarget)> {
            let entries = entries.iter().chain(more.iter().copied());
            entries
                .map(|(name, target)| (name.clone(), (*target).clone()))
                .collect()
        };
        let sides = [with(&[&left]), with(&[&right])];
        entries.extend([left, right]);
        for side in &sides {
            let side: Vec<_> = side
                .iter()
                .map(|(name, target)| (&**name, target))
                .collect();
            steps.push(project.step(&[&base], &side).await);
        }
        let [source, target] = &steps[steps.len() - 2..] else {
            unreachable!()
        };
        let (merged, weave) = project.merge(&base, source, target).await;
        steps.push(merged);
        products.push(weave);
    }
    let read = rows_read(pool, &["canonical_objects"]).await;
    project
        .publish(
            &start,
            steps,
            products,
            "merges",
            LayerMutationMode::Advance,
        )
        .await;
    let read = rows_read(pool, &["canonical_objects"]).await - read;
    assert!(read < (2 * MERGES * FOLDERS) as i64, "{read} rows read");
}
