//! What a transaction reads and makes durable before its locks.
use super::*;
use crate::v3::closure::{lineage, verify_tree_closure};
use crate::v3::observations::assertions;
use crate::v3::space_steps::SpaceSteps;
use crate::v3::transaction_plan::ViewChange;
use crate::v3::transaction_products::{PreparedProduct, prepare_products};
use crate::v3::{load_authority, load_space_descriptors, transaction_authorization};
use V3StoreError::{
    CorruptObject, IdentityMismatch, InvalidCapability, InvalidDescriptor, NotFound,
};
use layrs_core::scm::{RepositoryViewId, StepId};
use std::collections::BTreeMap;

/// Small files, each made durable by itself: together they share the disk's
/// flushes.
const STEPS_WRITTEN_TOGETHER: usize = 16;

pub(super) struct Prepared {
    pub authority: SpaceAuthority,
    pub policy: PolicySet,
    pub snapshot: AuthorizationSnapshot,
    pub snapshot_object: PreparedCasObject,
    pub timestamp: Timestamp,
    pub content: Result<Content, Rejection>,
}

/// All that a transaction adds to its Space.
pub(super) struct Content {
    pub steps: Vec<(Step, PreparedCasObject)>,
    pub closure: VerifiedClosure,
    pub assertions: Vec<assertions::PreparedAssertion>,
    pub products: Vec<PreparedProduct>,
    pub policies: transaction_policy::PreparedPolicies,
    pub view: Option<PreparedView>,
}

pub(super) struct PreparedView {
    pub planned: PlannedView,
    pub planned_object: PreparedCasObject,
    pub proposed: RepositoryView,
    pub proposed_object: PreparedCasObject,
}

impl PgTransactionStore {
    pub(super) async fn prepare(&self, submission: Submission<'_>) -> V3StoreResult<Prepared> {
        let Submission {
            principal,
            request,
            scope,
        } = submission;
        let authority = load_authority(self.repository.pool(), &request.space_id).await?;
        let cursor_is_current = self.check_cursor(principal, request, &authority)?;
        let policy: PolicySet = read_json(
            self.repository.pool(),
            "SELECT canonical_record_jcs FROM policy_sets WHERE space_id=$1 AND policy_set_id=$2",
            &request.space_id,
            authority.policy_set_id.as_str(),
        )
        .await?;
        policy
            .validate_v3()
            .map_err(|e| CorruptObject(e.to_string()))?;
        let timestamp = collaboration::now()?;
        let (snapshot, snapshot_object, authorized) = transaction_authorization::snapshot(
            &self.repository,
            principal,
            request,
            &authority,
            &policy,
            &timestamp,
            scope,
        )
        .await?;
        let content = match check_session(submission, &authority, authorized, cursor_is_current) {
            Ok(()) => decided(self.content(submission, &authority, &policy).await)?,
            Err(rejection) => Err(rejection),
        };
        Ok(Prepared {
            authority,
            policy,
            snapshot,
            snapshot_object,
            timestamp,
            content,
        })
    }

    /// False for a cursor of an earlier authorization epoch.
    fn check_cursor(
        &self,
        principal: &PrincipalContext,
        request: &SyncTransactionRequest,
        authority: &SpaceAuthority,
    ) -> V3StoreResult<bool> {
        let Some(cursor) = &request.known_event_cursor else {
            return Ok(true);
        };
        match self.cursors.verify(
            cursor,
            &request.space_id,
            &principal.principal_id,
            authority.authorization_epoch,
        ) {
            Ok(sequence) if sequence > authority.watermark_sequence => {
                Err(V3StoreError::InvalidCursor)
            }
            Ok(_) => Ok(true),
            Err(V3StoreError::AuthorizationEpochChanged) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn content(
        &self,
        submission: Submission<'_>,
        authority: &SpaceAuthority,
        policy: &PolicySet,
    ) -> Checked<Content> {
        let Submission {
            principal, request, ..
        } = submission;
        let space = &request.space_id;
        let assertions = assertions::prepare(principal, request)?;
        let policies = self.policies(request, authority).await?;
        if let Some(mutation) = &request.view_mutation {
            if mutation.verify_captured_policy_versions(policy).is_err() {
                return Err(refuse(
                    RejectionCode::AuthorizationEpochChanged,
                    "Policy versions differ from captured authority",
                ));
            }
        }
        let mut steps = SpaceSteps::with(self.repository.pool(), space, &request.steps).await?;
        assertions::validate_steps(&assertions, &mut steps).await?;
        if !steps.has_parents_of_new() {
            return Err(refuse(
                RejectionCode::MissingParent,
                "Step parent closure is not available in this Space",
            ));
        }
        let mut closure = self.closure(request, &mut steps).await?;
        let new_steps: Vec<_> = (request.steps.iter())
            .filter(|step| steps.is_new(step.id()))
            .cloned()
            .collect();
        let step_objects = self.prepare_steps(&new_steps, space).await?;
        let envelopes = self.envelopes(principal, request).await?;
        let products = prepare_products(&self.repository, space, &envelopes, &mut steps)
            .await
            .map_err(|stop| match stop {
                Stop::Failed(NotFound) => refuse(
                    RejectionCode::MissingObject,
                    "Product dependency unavailable",
                ),
                stop => stop,
            })?;
        lineage::validate(
            &self.repository,
            space,
            &new_steps,
            &mut steps,
            &envelopes,
            &mut closure,
        )
        .await
        .map_err(|error| match error {
            NotFound | IdentityMismatch | CorruptObject(_) | InvalidDescriptor(_) => refuse(
                RejectionCode::ImmutableObjectMismatch,
                "Conflict origin or partial resolution lineage failed verification",
            ),
            error => error.into(),
        })?;
        let view = match &request.view_mutation {
            Some(mutation) => Some(
                self.view(mutation, authority, &products, &mut steps)
                    .await?,
            ),
            None => None,
        };
        Ok(Content {
            steps: new_steps.into_iter().zip(step_objects).collect(),
            closure,
            assertions,
            products,
            policies,
            view,
        })
    }

    async fn policies(
        &self,
        request: &SyncTransactionRequest,
        authority: &SpaceAuthority,
    ) -> Checked<transaction_policy::PreparedPolicies> {
        if request.policy_root_mutation.as_ref().is_some_and(|root| {
            root.expected_policy_set_id != authority.policy_set_id
                || root.expected_authorization_epoch != authority.authorization_epoch
        }) {
            return Err(refuse(
                RejectionCode::AuthorizationEpochChanged,
                "PolicyRoot expected ID and epoch differ from current authority",
            ));
        }
        if !transaction_policy::required(request) {
            return Ok(Default::default());
        }
        transaction_policy::prepare(&self.repository, request)
            .await
            .map_err(|error| match error {
                NotFound => refuse(
                    RejectionCode::MissingObject,
                    "Policy closure unavailable in this Space",
                ),
                IdentityMismatch | CorruptObject(_) | InvalidDescriptor(_) | InvalidCapability => {
                    refuse(
                        RejectionCode::PolicyRejected,
                        "Policy identity, closure or supported v1 rules failed validation",
                    )
                }
                error => error.into(),
            })
    }

    async fn closure(
        &self,
        request: &SyncTransactionRequest,
        steps: &mut SpaceSteps,
    ) -> Checked<VerifiedClosure> {
        let roots = (request.steps.iter())
            .map(|step| ObjectId::parse(step.root_tree_id().as_str()).expect("typed TreeId"))
            .collect();
        verify_tree_closure(&self.repository, &request.space_id, roots, steps)
            .await
            .map_err(|error| match error {
                NotFound => refuse(
                    RejectionCode::MissingObject,
                    "Step content closure is incomplete",
                ),
                IdentityMismatch | CorruptObject(_) | InvalidDescriptor(_) => refuse(
                    RejectionCode::ImmutableObjectMismatch,
                    "Step content closure failed verification",
                ),
                error => error.into(),
            })
    }

    /// The Products of the request, Policies apart, and the stored Decisions
    /// it refers to.
    async fn envelopes(
        &self,
        principal: &PrincipalContext,
        request: &SyncTransactionRequest,
    ) -> Checked<Vec<ProductEnvelope>> {
        let mut envelopes = transaction_choose::products(&self.repository, request)
            .await
            .map_err(|error| match error {
                NotFound => refuse(
                    RejectionCode::MissingObject,
                    "Decision Product unavailable in this Space",
                ),
                IdentityMismatch | CorruptObject(_) => refuse(
                    RejectionCode::ImmutableObjectMismatch,
                    "Decision Product failed CAS verification",
                ),
                error => error.into(),
            })?;
        envelopes.retain(|envelope| !matches!(envelope, ProductEnvelope::Policy { .. }));
        for envelope in &envelopes {
            let ProductEnvelope::Decision { record, .. } = envelope else {
                continue;
            };
            if record.decided_by != principal.actor_id
                || record.reason.trim().is_empty()
                || record.reason.len() > 4096
            {
                return Err(refuse(
                    RejectionCode::PermissionDenied,
                    "Decision requires the authenticated actor and an explicit bounded reason",
                ));
            }
        }
        Ok(envelopes)
    }

    async fn view(
        &self,
        mutation: &RepositoryViewMutation,
        authority: &SpaceAuthority,
        products: &[PreparedProduct],
        steps: &mut SpaceSteps,
    ) -> Checked<PreparedView> {
        let space = &authority.space_id;
        let current = self.read_view(space, &authority.repository_view_id).await?;
        let expected_id = &mutation.expected_current_view_id;
        let historical: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM repository_view_history WHERE space_id=$1 AND generation=$2 AND repository_view_id=$3)")
            .bind(space.as_str()).bind(i64_from_u64(mutation.expected_generation)?).bind(expected_id.as_str()).fetch_one(self.repository.pool()).await?;
        if !historical {
            return Err(refuse(
                RejectionCode::ViewGenerationConflict,
                "expected View is not in generation history",
            ));
        }
        let expected = self.read_view(space, expected_id).await?;
        let proposed = match &mutation.proposed_view {
            ProposedRepositoryView::Inline { view } => view.clone(),
            ProposedRepositoryView::Stored { repository_view_id } => self
                .read_view(space, repository_view_id)
                .await
                .map_err(|error| match error {
                    NotFound => refuse(RejectionCode::MissingObject, "proposed View unavailable"),
                    error => error.into(),
                })?,
        };
        let change = ViewChange {
            current: &current,
            generation: authority.repository_view_generation,
            expected: &expected,
            proposed: &proposed,
            mutation,
        };
        let mut histories = BTreeMap::new();
        for (layer, heads) in change.related_heads() {
            if steps.has(&heads).await? {
                histories.insert(layer, steps.ancestry(&heads).await?);
            }
        }
        let decisions = (products.iter())
            .filter_map(|product| match &product.envelope {
                ProductEnvelope::Decision { record, .. } => {
                    Some((product.envelope.object_id().clone(), record.clone()))
                }
                _ => None,
            })
            .collect();
        let planned = change.plan(&histories, &decisions)?;
        self.check_names(space, &proposed, products).await?;
        Ok(PreparedView {
            planned_object: self.view_object(&planned.view).await?,
            planned,
            proposed_object: self.view_object(&proposed).await?,
            proposed,
        })
    }

    /// Every Layer, Marker and Release that a View names is admitted, or comes
    /// with it.
    async fn check_names(
        &self,
        space: &SpaceId,
        view: &RepositoryView,
        products: &[PreparedProduct],
    ) -> Checked {
        let pool = self.repository.pool();
        for heads in view.layer_heads() {
            let brought = products.iter().any(|product| {
                matches!(&product.envelope, ProductEnvelope::Layer { product_id, .. } if product_id == heads.layer_id())
            });
            let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM current_layer_definitions WHERE space_id=$1 AND layer_id=$2)")
                .bind(space.as_str()).bind(heads.layer_id().as_str()).fetch_one(pool).await?;
            if !exists && !brought {
                return Err(refuse(
                    RejectionCode::MissingObject,
                    "Layer definition unavailable",
                ));
            }
        }
        let markers = view.marker_ids().iter().map(|id| ("marker", id.as_str()));
        let releases = view.release_ids().iter().map(|id| ("release", id.as_str()));
        for (kind, id) in markers.chain(releases) {
            let brought = products.iter().any(|p| p.envelope.logical_id() == id);
            let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM products WHERE space_id=$1 AND product_kind=$2 AND logical_id=$3)")
                .bind(space.as_str()).bind(kind).bind(id).fetch_one(pool).await?;
            if !exists && !brought {
                return Err(refuse(
                    RejectionCode::MissingObject,
                    "named reference unavailable",
                ));
            }
        }
        Ok(())
    }

    async fn read_view(
        &self,
        space: &SpaceId,
        id: &RepositoryViewId,
    ) -> V3StoreResult<RepositoryView> {
        let query = "SELECT canonical_record_jcs FROM repository_views WHERE space_id=$1 AND repository_view_id=$2";
        read_json(self.repository.pool(), query, space, id.as_str()).await
    }

    async fn view_object(&self, view: &RepositoryView) -> V3StoreResult<PreparedCasObject> {
        let id = ObjectId::parse(view.id().as_str()).expect("typed RepositoryViewId");
        let bytes = serde_jcs::to_vec(view).map_err(json_error)?;
        let cas = self.repository.cas();
        cas.store_canonical(ObjectKind::RepositoryView, id, bytes)
            .await
    }

    /// The Steps as durable CAS objects, in the given order.
    async fn prepare_steps(
        &self,
        steps: &[Step],
        space: &SpaceId,
    ) -> V3StoreResult<Vec<PreparedCasObject>> {
        let ids: Vec<_> = steps.iter().map(Step::id).map(StepId::as_str).collect();
        let existing = load_space_descriptors(self.repository.pool(), space, &ids).await?;
        stream::iter(steps)
            .map(|step| self.prepare_step(step, existing.get(step.id().as_str())))
            .buffered(STEPS_WRITTEN_TOGETHER)
            .boxed()
            .try_collect()
            .await
    }

    async fn prepare_step(
        &self,
        step: &Step,
        existing: Option<&ObjectDescriptor>,
    ) -> V3StoreResult<PreparedCasObject> {
        let cas = self.repository.cas();
        if let Some(existing) = existing {
            return cas.verify_existing(existing).await;
        }
        let id = ObjectId::parse(step.id().as_str()).expect("typed StepId");
        let bytes = serde_jcs::to_vec(step).map_err(json_error)?;
        cas.store_canonical(ObjectKind::Step, id, bytes).await
    }
}

/// What refuses a transaction before its content is read. A scoped session can
/// still end once its captured View or policy epoch has moved: its content may
/// never have been uploaded after that race.
fn check_session(
    submission: Submission<'_>,
    authority: &SpaceAuthority,
    authorized: bool,
    cursor_is_current: bool,
) -> Result<(), Rejection> {
    let captured = submission.scope.filter(|scope| scope.integration.is_none());
    if let Some(source) = captured.map(|scope| &scope.source) {
        let policy_moved = authority.policy_set_id != source.expected_policy_set_id
            || authority.authorization_epoch != source.expected_authorization_epoch;
        let view_moved = authority.repository_view_id != source.expected_repository_view_id
            || authority.repository_view_generation != source.expected_generation;
        if policy_moved || view_moved {
            return Err(reject(
                if policy_moved {
                    RejectionCode::AuthorizationEpochChanged
                } else {
                    RejectionCode::ViewGenerationConflict
                },
                "scoped patch captured authority differs from the current Space",
            ));
        }
    }
    if !authorized {
        return Err(reject(
            RejectionCode::PermissionDenied,
            "transaction policy denied",
        ));
    }
    if !cursor_is_current {
        // The outcome is stored, so that the client can release this exact
        // request. A concurrent attempt that succeeded still wins.
        return Err(reject(
            RejectionCode::AuthorizationEpochChanged,
            "event cursor belongs to a previous authorization epoch; refresh before a new transaction",
        ));
    }
    let valid = submission.request.validate_v3();
    valid.map_err(|error| reject(RejectionCode::InvalidRequest, error.to_string()))
}
