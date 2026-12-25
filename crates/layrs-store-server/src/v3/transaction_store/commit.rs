//! Writes a transaction, its receipt and its events under the Space's lock.
use super::prepare::{Content, Prepared, PreparedView};
use super::*;
use crate::v3::closure::insert_tree_edges;
use crate::v3::transaction_products::{insert_products, install_layer_definitions};
use crate::v3::{PgCatalogStore, PgCollaborationStore, observations};
use layrs_core::scm::StepId;

impl PgTransactionStore {
    pub(super) async fn commit(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        submission: Submission<'_>,
        prepared: Prepared,
        next_sequence: u64,
    ) -> V3StoreResult<PersistedReceipt> {
        let request = submission.request;
        let events = Events::from(submission, &prepared.timestamp, next_sequence)?;
        let mut commit = Commit {
            store: self,
            catalog: PgCatalogStore::new(self.repository.clone()),
            tx,
            submission,
            authority: &prepared.authority,
            receipt: receipt(submission, &prepared, events.transaction_id.clone()),
            events,
        };
        commit
            .insert_snapshot(&prepared.snapshot, &prepared.snapshot_object)
            .await?;
        if let Ok(content) = &prepared.content {
            commit.admit_steps(content).await?;
            commit.admit_products(content).await?;
            if let Some(view) = &content.view {
                commit.accept_view(view).await?;
            }
            if let (Some(mutation), Some((set, _))) =
                (&request.policy_root_mutation, &content.policies.proposed)
            {
                commit.accept_policy_root(mutation, set).await?;
            }
        }
        let canonical_jcs = commit.insert_receipt(prepared.content.is_ok()).await?;
        if let Ok(content) = &prepared.content {
            commit.record_candidate().await?;
            let transaction = &commit.events.transaction_id;
            install_layer_definitions(commit.tx, &request.space_id, &content.products, transaction)
                .await?;
            commit.record_integration().await?;
            commit.publish_view().await?;
            commit.insert_events().await?;
        }
        Ok(PersistedReceipt {
            receipt: commit.receipt,
            canonical_jcs,
        })
    }
}

/// The receipt of a transaction that changed nothing yet.
fn receipt(
    submission: Submission<'_>,
    prepared: &Prepared,
    transaction_id: TransactionId,
) -> SyncTransactionReceipt {
    let Submission {
        principal, request, ..
    } = submission;
    let epoch = prepared.authority.authorization_epoch;
    let rejection = prepared.content.as_ref().err();
    SyncTransactionReceipt {
        protocol: SyncV3Protocol::V3,
        message_type: TransactionReceiptType::Receipt,
        principal_id: principal.principal_id.clone(),
        authorization_epoch: epoch,
        resulting_authorization_epoch: epoch,
        authorization_snapshot_id: prepared.snapshot.authorization_snapshot_id.clone(),
        current_policy_set_id: prepared.snapshot.policy_set_id.clone(),
        space_id: request.space_id.clone(),
        client_id: request.client_id.clone(),
        idempotency_key: request.idempotency_key.clone(),
        request_digest: request.request_digest.clone(),
        transaction_id,
        status: match rejection {
            Some(_) => ReceiptStatus::Rejected,
            None => ReceiptStatus::Applied,
        },
        accepted_step_ids: vec![],
        accepted_observation_ids: vec![],
        accepted_repository_view_ids: vec![],
        accepted_policy_set_ids: vec![],
        accepted_products: vec![],
        view_result: Nullable::null(),
        policy_root_result: Nullable::null(),
        policy_decisions: vec![],
        rejections: rejection.into_iter().cloned().collect(),
        event_ids: vec![],
        first_event_sequence: Nullable::null(),
        last_event_sequence: Nullable::null(),
        event_cursor: Nullable::null(),
        stored_at: prepared.timestamp.clone(),
    }
}

/// The events of a transaction, numbered from the next one of its Space.
struct Events {
    first: u64,
    digest: String,
    actor: EventActor,
    transaction_id: TransactionId,
    created_at: Timestamp,
    list: Vec<SpaceEvent>,
}

impl Events {
    fn from(submission: Submission<'_>, created_at: &Timestamp, first: u64) -> V3StoreResult<Self> {
        let digest = &submission.request.request_digest.as_str()["blake3:".len()..];
        Ok(Self {
            first,
            digest: digest.into(),
            actor: EventActor {
                kind: ActorKind::Account,
                actor_id: submission.principal.actor_id.clone(),
                device_id: Nullable::null(),
            },
            transaction_id: TransactionId::parse(format!("transaction:{digest}"))
                .map_err(V3StoreError::Backend)?,
            created_at: created_at.clone(),
            list: vec![],
        })
    }

    fn next(&self) -> u64 {
        self.first + self.list.len() as u64
    }

    fn next_id(&self) -> EventId {
        EventId::parse(format!("event:{}:{:020}", self.digest, self.next()))
            .expect("valid deterministic event ID")
    }
}

macro_rules! append {
    ($events:expr, $kind:ident, $payload:expr) => {{
        let payload = $payload;
        let events = &mut $events;
        events.list.push(SpaceEvent::$kind {
            sequence: events.next(),
            event_id: events.next_id(),
            actor: events.actor.clone(),
            transaction_id: events.transaction_id.clone(),
            payload,
            created_at: events.created_at.clone(),
        });
    }};
}

struct Commit<'a, 'tx> {
    store: &'a PgTransactionStore,
    catalog: PgCatalogStore,
    tx: &'a mut Transaction<'tx, Postgres>,
    submission: Submission<'a>,
    authority: &'a SpaceAuthority,
    receipt: SyncTransactionReceipt,
    events: Events,
}

impl<'a> Commit<'a, '_> {
    fn space(&self) -> &'a SpaceId {
        &self.submission.request.space_id
    }

    async fn insert_snapshot(
        &mut self,
        snapshot: &AuthorizationSnapshot,
        object: &PreparedCasObject,
    ) -> V3StoreResult<()> {
        let space = self.space();
        self.catalog.install(self.tx, space, &[object]).await?;
        sqlx::query("INSERT INTO authorization_snapshots(authorization_snapshot_id,space_id,principal_id,policy_set_id,authorization_epoch,request_binding_jcs,decisions_jcs,canonical_record_jcs,evaluated_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9::timestamptz) ON CONFLICT DO NOTHING")
            .bind(snapshot.authorization_snapshot_id.as_str()).bind(space.as_str()).bind(self.submission.principal.principal_id.as_str()).bind(snapshot.policy_set_id.as_str()).bind(i64_from_u64(snapshot.authorization_epoch)?).bind(jcs(&snapshot.request_binding)?).bind(jcs(&snapshot.decisions)?).bind(jcs(snapshot)?).bind(snapshot.evaluated_at.as_str()).execute(&mut **self.tx).await?;
        Ok(())
    }

    async fn admit_steps(&mut self, content: &Content) -> V3StoreResult<()> {
        let Submission {
            principal, request, ..
        } = self.submission;
        let space = &request.space_id;
        let received_at = self.events.created_at.clone();
        let objects: Vec<_> = content.steps.iter().map(|(_, object)| object).collect();
        self.catalog.install(self.tx, space, &objects).await?;
        let steps: Vec<_> = content.steps.iter().map(|(step, _)| step).collect();
        let first_admitted = insert_steps(self.tx, space, &steps).await?;
        let mut step_ids: Vec<_> = steps.iter().map(|step| step.id().clone()).collect();
        step_ids.sort();
        // The observations that the server generates are effects of a first
        // admission; the receipt acknowledges only those of the client.
        let mut observation_ids = observations::record_admissions(
            self.tx,
            principal,
            space,
            &request.request_digest,
            &first_admitted,
            &received_at,
        )
        .await?;
        let (accepted, added) = observations::assertions::insert(
            self.tx,
            principal,
            space,
            &request.request_digest,
            &content.assertions,
            &received_at,
        )
        .await?;
        observation_ids.extend(added);
        observation_ids.sort();
        insert_tree_edges(self.tx, &content.closure).await?;
        self.receipt.accepted_observation_ids = accepted;
        self.receipt.accepted_step_ids = step_ids.clone();
        if !step_ids.is_empty() || !observation_ids.is_empty() {
            let payload = StepsAcceptedPayload {
                step_ids,
                observation_ids,
            };
            append!(self.events, StepsAccepted, payload);
        }
        Ok(())
    }

    async fn admit_products(&mut self, content: &Content) -> V3StoreResult<()> {
        let space = self.space();
        let mut accepted =
            insert_products(self.tx, &self.catalog, space, &content.products).await?;
        accepted.extend(
            transaction_policy::install(self.tx, &self.catalog, space, &content.policies).await?,
        );
        accepted.sort();
        self.receipt.accepted_products = accepted.clone();
        if !accepted.is_empty() {
            let payload = ProductsAcceptedPayload { products: accepted };
            append!(self.events, ProductsAccepted, payload);
        }
        for product in content.products.iter().filter(|product| !product.existing) {
            if let ProductEnvelope::Layer {
                product_id,
                product_object_id,
                ..
            } = &product.envelope
            {
                let payload = LayerDefinitionChangedPayload {
                    layer_id: product_id.clone(),
                    previous_product_object_id: Nullable::null(),
                    product_object_id: product_object_id.clone(),
                };
                append!(self.events, LayerDefinitionChanged, payload);
            }
        }
        Ok(())
    }

    async fn accept_view(&mut self, prepared: &PreparedView) -> V3StoreResult<()> {
        let Some(mutation) = &self.submission.request.view_mutation else {
            return Ok(());
        };
        let PlannedView {
            view,
            layers,
            outcome,
        } = &prepared.planned;
        for (view, object) in [
            (&prepared.proposed, &prepared.proposed_object),
            (view, &prepared.planned_object),
        ] {
            insert_view(self.tx, &self.catalog, view, object).await?;
            let accepted = &mut self.receipt.accepted_repository_view_ids;
            accepted.push(view.id().clone());
            accepted.sort();
            accepted.dedup();
        }
        let authority = self.authority;
        let old_generation = authority.repository_view_generation;
        let changed = view.id() != &authority.repository_view_id;
        let result = RepositoryViewResult {
            mutation_id: mutation.mutation_id.clone(),
            outcome: *outcome,
            old_repository_view_id: authority.repository_view_id.clone(),
            proposed_repository_view_id: mutation.proposed_view.id().clone(),
            new_repository_view_id: view.id().clone(),
            old_generation,
            new_generation: old_generation + u64::from(changed),
            layer_results: layers.clone(),
            event_id: Nullable(changed.then(|| self.events.next_id())),
        };
        self.receipt.view_result = Nullable::some(result.clone());
        if changed {
            let payload = RepositoryViewChangedPayload {
                mutation_id: result.mutation_id,
                outcome: result.outcome,
                old_repository_view_id: result.old_repository_view_id,
                proposed_repository_view_id: result.proposed_repository_view_id,
                new_repository_view_id: result.new_repository_view_id,
                old_generation: result.old_generation,
                new_generation: result.new_generation,
                layer_results: result.layer_results,
            };
            append!(self.events, RepositoryViewChanged, payload);
        }
        Ok(())
    }

    async fn accept_policy_root(
        &mut self,
        mutation: &PolicyRootMutation,
        set: &PolicySet,
    ) -> V3StoreResult<()> {
        let old_epoch = self.authority.authorization_epoch;
        let old_policy_set = &self.authority.policy_set_id;
        let changed = set.policy_set_id != *old_policy_set;
        let epoch = old_epoch
            .checked_add(u64::from(changed))
            .ok_or_else(|| V3StoreError::Backend("authorization epoch overflow".into()))?;
        let receipt = &mut self.receipt;
        receipt
            .accepted_policy_set_ids
            .push(set.policy_set_id.clone());
        receipt.current_policy_set_id = set.policy_set_id.clone();
        receipt.resulting_authorization_epoch = epoch;
        receipt.policy_root_result = Nullable::some(PolicyRootResult {
            mutation_id: mutation.mutation_id.clone(),
            outcome: if changed {
                PolicyRootOutcome::Changed
            } else {
                PolicyRootOutcome::NoOp
            },
            old_policy_set_id: old_policy_set.clone(),
            proposed_policy_set_id: set.policy_set_id.clone(),
            new_policy_set_id: set.policy_set_id.clone(),
            old_authorization_epoch: old_epoch,
            new_authorization_epoch: epoch,
            event_id: Nullable(changed.then(|| self.events.next_id())),
        });
        if changed {
            let space = self.space();
            sqlx::query("INSERT INTO policy_root_history(space_id,authorization_epoch,policy_set_id) VALUES($1,$2,$3)").bind(space.as_str()).bind(i64_from_u64(epoch)?).bind(set.policy_set_id.as_str()).execute(&mut **self.tx).await?;
            sqlx::query("UPDATE spaces SET current_policy_set_id=$2,authorization_epoch=$3 WHERE space_id=$1").bind(space.as_str()).bind(set.policy_set_id.as_str()).bind(i64_from_u64(epoch)?).execute(&mut **self.tx).await?;
            let payload = PolicyRootChangedPayload {
                mutation_id: mutation.mutation_id.clone(),
                old_policy_set_id: old_policy_set.clone(),
                new_policy_set_id: set.policy_set_id.clone(),
                old_authorization_epoch: old_epoch,
                new_authorization_epoch: epoch,
            };
            append!(self.events, PolicyRootChanged, payload);
        }
        Ok(())
    }

    /// Completes the receipt with the events and stores it. Returns its bytes.
    async fn insert_receipt(&mut self, applied: bool) -> V3StoreResult<Vec<u8>> {
        let Submission {
            principal, request, ..
        } = self.submission;
        let last = self.events.next() - 1;
        let receipt = &mut self.receipt;
        if applied {
            receipt.event_cursor = Nullable::some(self.store.cursors.issue(
                &request.space_id,
                &principal.principal_id,
                receipt.resulting_authorization_epoch,
                last,
            )?);
        }
        if !self.events.list.is_empty() {
            let ids = self.events.list.iter().map(SpaceEvent::event_id);
            receipt.event_ids = ids.cloned().collect();
            receipt.first_event_sequence = Nullable::some(self.events.first);
            receipt.last_event_sequence = Nullable::some(last);
        }
        receipt
            .validate_v3()
            .map_err(|e| V3StoreError::CorruptObject(e.to_string()))?;
        let canonical_jcs = receipt.canonical_storage_bytes().map_err(json_error)?;
        sqlx::query("INSERT INTO sync_transactions(transaction_id,space_id,client_id,idempotency_key,request_digest,principal_id,authorization_snapshot_id,authorization_epoch,resulting_authorization_epoch,receipt_canonical_jcs,receipt_digest,first_event_sequence,last_event_sequence) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$13,$9,$10,$11,$12)")
            .bind(receipt.transaction_id.as_str()).bind(request.space_id.as_str()).bind(request.client_id.as_str()).bind(request.idempotency_key.as_str()).bind(request.request_digest.as_str()).bind(principal.principal_id.as_str()).bind(receipt.authorization_snapshot_id.as_str()).bind(i64_from_u64(receipt.authorization_epoch)?).bind(std::str::from_utf8(&canonical_jcs).map_err(|e|V3StoreError::Backend(e.to_string()))?).bind(receipt.computed_storage_digest().map_err(json_error)?.as_str()).bind(receipt.first_event_sequence.0.map(|v|v as i64)).bind(receipt.last_event_sequence.0.map(|v|v as i64)).bind(i64_from_u64(receipt.resulting_authorization_epoch)?).execute(&mut **self.tx).await?;
        Ok(canonical_jcs)
    }

    /// The Step of a scoped patch that only proposes it for a review.
    async fn record_candidate(&mut self) -> V3StoreResult<()> {
        let Submission {
            principal,
            request,
            scope: Some(scope),
        } = self.submission
        else {
            return Ok(());
        };
        let Some(candidate_id) = &scope.candidate_id else {
            return Ok(());
        };
        let source = &scope.source;
        let [step] = request.steps.as_slice() else {
            return Err(V3StoreError::IdentityMismatch);
        };
        if request.view_mutation.is_some()
            || !(self.receipt.accepted_step_ids.iter()).all(|id| id == step.id())
        {
            return Err(V3StoreError::IdentityMismatch);
        }
        let changed_paths: Vec<_> = source.changes.iter().map(|change| &change.path).collect();
        sqlx::query("INSERT INTO layrs_collaboration.scoped_patch_candidates(space_id,candidate_id,candidate_step_id,candidate_root_tree_id,source_request_digest,capture_digest,author_principal_id,layer_id,base_step_id,base_root_tree_id,expected_view_id,expected_policy_set_id,expected_authorization_epoch,changed_paths_jcs,transaction_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)")
            .bind(source.space_id.as_str()).bind(candidate_id).bind(step.id().as_str()).bind(step.root_tree_id().as_str()).bind(source.request_digest.as_str()).bind(source.capture_digest.as_str()).bind(principal.principal_id.as_str()).bind(source.layer_id.as_str()).bind(source.base_step_id.as_str()).bind(source.base_root_tree_id.as_str()).bind(source.expected_repository_view_id.as_str()).bind(source.expected_policy_set_id.as_str()).bind(i64_from_u64(source.expected_authorization_epoch)?).bind(jcs(&changed_paths)?).bind(self.receipt.transaction_id.as_str())
            .execute(&mut **self.tx).await?;
        Ok(())
    }

    async fn record_integration(&mut self) -> V3StoreResult<()> {
        let Submission {
            principal, scope, ..
        } = self.submission;
        let reviews = PgCollaborationStore::new(self.store.repository.clone());
        match scope.and_then(|scope| scope.integration.as_ref()) {
            Some(binding) => {
                reviews
                    .record_scoped_integration(
                        self.tx,
                        principal,
                        self.authority,
                        binding,
                        &self.receipt,
                    )
                    .await
            }
            None => {
                reviews
                    .record_review_integrations(self.tx, principal, &self.receipt)
                    .await
            }
        }
    }

    async fn publish_view(&mut self) -> V3StoreResult<()> {
        let space = self.space();
        let result = self.receipt.view_result.as_ref();
        let Some(result) = result.filter(|view| view.new_generation != view.old_generation) else {
            return Ok(());
        };
        let view = result.new_repository_view_id.as_str();
        let generation = i64_from_u64(result.new_generation)?;
        sqlx::query("UPDATE spaces SET current_repository_view_id=$2,current_repository_view_generation=$3 WHERE space_id=$1").bind(space.as_str()).bind(view).bind(generation).execute(&mut **self.tx).await?;
        sqlx::query("INSERT INTO repository_view_history(space_id,generation,repository_view_id,transaction_id) VALUES($1,$2,$3,$4)").bind(space.as_str()).bind(generation).bind(view).bind(self.receipt.transaction_id.as_str()).execute(&mut **self.tx).await?;
        sqlx::query("DELETE FROM current_layer_heads_projection WHERE space_id=$1")
            .bind(space.as_str())
            .execute(&mut **self.tx)
            .await?;
        sqlx::query("INSERT INTO current_layer_heads_projection(space_id,repository_view_id,repository_view_generation,layer_id,step_id) SELECT space_id,repository_view_id,$3,layer_id,step_id FROM repository_view_layer_heads WHERE space_id=$1 AND repository_view_id=$2").bind(space.as_str()).bind(view).bind(generation).execute(&mut **self.tx).await?;
        Ok(())
    }

    async fn insert_events(&mut self) -> V3StoreResult<()> {
        let space = self.space();
        if self.events.list.is_empty() {
            return Ok(());
        }
        for event in &self.events.list {
            sqlx::query("INSERT INTO space_events(space_id,sequence,event_id,transaction_id,event_kind,actor_kind,actor_id,payload_canonical_jcs,created_at) VALUES($1,$2,$3,$4,$5,'account',$6,$7,$8::timestamptz)").bind(space.as_str()).bind(i64_from_u64(event.sequence())?).bind(event.event_id().as_str()).bind(self.receipt.transaction_id.as_str()).bind(event.kind()).bind(event.actor().actor_id.as_str()).bind(jcs(event)?).bind(self.events.created_at.as_str()).execute(&mut **self.tx).await?;
        }
        sqlx::query("UPDATE spaces SET next_event_sequence=$2 WHERE space_id=$1")
            .bind(space.as_str())
            .bind(i64_from_u64(self.events.next())?)
            .execute(&mut **self.tx)
            .await?;
        Ok(())
    }
}

async fn insert_view(
    tx: &mut Transaction<'_, Postgres>,
    catalog: &PgCatalogStore,
    view: &RepositoryView,
    object: &PreparedCasObject,
) -> V3StoreResult<()> {
    catalog.install(tx, view.space_id(), &[object]).await?;
    sqlx::query("INSERT INTO repository_views(repository_view_id,space_id,canonical_record_jcs) VALUES($1,$2,$3) ON CONFLICT DO NOTHING").bind(view.id().as_str()).bind(view.space_id().as_str()).bind(jcs(view)?).execute(&mut **tx).await?;
    for heads in view.layer_heads() {
        for step in heads.step_ids() {
            sqlx::query("INSERT INTO repository_view_layer_heads(space_id,repository_view_id,layer_id,step_id) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING").bind(view.space_id().as_str()).bind(view.id().as_str()).bind(heads.layer_id().as_str()).bind(step.as_str()).execute(&mut **tx).await?;
        }
    }
    for marker in view.marker_ids() {
        sqlx::query("INSERT INTO repository_view_markers(space_id,repository_view_id,marker_id,marker_product_object_id) SELECT $1,$2,$3,product_object_id FROM products WHERE space_id=$1 AND product_kind='marker' AND logical_id=$3 ON CONFLICT DO NOTHING").bind(view.space_id().as_str()).bind(view.id().as_str()).bind(marker.as_str()).execute(&mut **tx).await?;
    }
    for release in view.release_ids() {
        sqlx::query("INSERT INTO repository_view_releases(space_id,repository_view_id,release_id,release_product_object_id) SELECT $1,$2,$3,product_object_id FROM products WHERE space_id=$1 AND product_kind='release' AND logical_id=$3 ON CONFLICT DO NOTHING").bind(view.space_id().as_str()).bind(view.id().as_str()).bind(release.as_str()).execute(&mut **tx).await?;
    }
    Ok(())
}

/// Records catalogued Steps and admits them to `space`. Returns, in the given
/// order, those it did not have.
async fn insert_steps(
    tx: &mut Transaction<'_, Postgres>,
    space: &SpaceId,
    steps: &[&Step],
) -> V3StoreResult<Vec<StepId>> {
    let ids: Vec<_> = steps.iter().map(|step| step.id().as_str()).collect();
    let trees: Vec<_> = steps
        .iter()
        .map(|step| step.root_tree_id().as_str())
        .collect();
    let records = steps.iter().map(jcs).collect::<V3StoreResult<Vec<_>>>()?;
    sqlx::query("INSERT INTO steps(step_id,root_tree_id,canonical_record_jcs) SELECT * FROM UNNEST($1::TEXT[],$2::TEXT[],$3::TEXT[]) ON CONFLICT DO NOTHING")
        .bind(&ids).bind(trees).bind(records).execute(&mut **tx).await?;
    let (mut children, mut ordinals, mut parents) = (vec![], vec![], vec![]);
    for step in steps {
        for (ordinal, parent) in step.parent_step_ids().iter().enumerate() {
            children.push(step.id().as_str());
            ordinals.push(ordinal as i32);
            parents.push(parent.as_str());
        }
    }
    sqlx::query("INSERT INTO step_parents(step_id,ordinal,parent_step_id) SELECT * FROM UNNEST($1::TEXT[],$2::INTEGER[],$3::TEXT[]) ON CONFLICT DO NOTHING")
        .bind(children).bind(ordinals).bind(parents).execute(&mut **tx).await?;
    let admitted: BTreeSet<String> = sqlx::query_scalar("INSERT INTO space_steps(space_id,step_id) SELECT $1,UNNEST($2::TEXT[]) ON CONFLICT DO NOTHING RETURNING step_id")
        .bind(space.as_str()).bind(&ids).fetch_all(&mut **tx).await?.into_iter().collect();
    Ok(steps
        .iter()
        .filter(|step| admitted.contains(step.id().as_str()))
        .map(|step| step.id().clone())
        .collect())
}
