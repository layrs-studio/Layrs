use async_trait::async_trait;
use layrs_core::scm::{ActorId, ObjectId, RepoPath, SpaceId, StepId, TreeId};
use layrs_sync::v3::{PrincipalId, ProductRoot};

use super::{V3StoreError, V3StoreResult};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrincipalContext {
    pub principal_id: PrincipalId,
    pub actor_id: ActorId,
    pub deployment_id: String,
    /// Stable authentication-subject digest. It is never accepted as a
    /// substitute for the authenticated Principal ID.
    pub subject_digest: String,
}

impl PrincipalContext {
    pub fn new(
        principal_id: PrincipalId,
        actor_id: ActorId,
        deployment_id: impl Into<String>,
        subject_digest: impl Into<String>,
    ) -> V3StoreResult<Self> {
        let deployment_id = deployment_id.into();
        let subject_digest = subject_digest.into();
        if !deployment_id.starts_with("deployment:")
            || deployment_id.len() > 139
            || subject_digest.is_empty()
            || subject_digest.len() > 1024
        {
            return Err(V3StoreError::InvalidCapability);
        }
        Ok(Self {
            principal_id,
            actor_id,
            deployment_id,
            subject_digest,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V3Action {
    Bootstrap,
    ReadProjection,
    ScopedPathWrite,
    PlanUpload,
    CompleteUpload,
    PlanFetch,
    FetchObject,
    ReadEvents,
    ApplyTransaction,
    AdministerPolicy,
    ReadAuditEvidence,
    ReadReviews,
    WriteReviews,
    ApproveReview,
    ScopedReviewRead,
    ScopedReviewWrite,
    ScopedReviewApprove,
    RunProof,
    ReadReleases,
    PublishRelease,
    RevokeRelease,
}

impl V3Action {
    pub const fn as_policy_action(self) -> &'static str {
        match self {
            Self::Bootstrap => "space.bootstrap",
            Self::ReadProjection => "space.bootstrap",
            Self::ScopedPathWrite => "transaction.apply",
            Self::PlanUpload => "object.plan_upload",
            Self::CompleteUpload => "object.complete_upload",
            Self::PlanFetch => "object.plan_fetch",
            Self::FetchObject => "object.fetch",
            Self::ReadEvents => "event.read",
            Self::ApplyTransaction => "transaction.apply",
            Self::AdministerPolicy => "policy.administer",
            Self::ReadAuditEvidence => "audit.read_evidence",
            Self::ReadReviews => "review.read",
            Self::WriteReviews => "review.write",
            Self::ApproveReview => "review.approve",
            Self::ScopedReviewRead => "review.read",
            Self::ScopedReviewWrite => "review.write",
            Self::ScopedReviewApprove => "review.approve",
            Self::RunProof => "proof.run",
            Self::ReadReleases => "release.read",
            Self::PublishRelease => "release.publish",
            Self::RevokeRelease => "release.revoke",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizationTarget {
    Space(SpaceId),
    Object {
        space_id: SpaceId,
        object_id: ObjectId,
    },
    Path {
        space_id: SpaceId,
        repo_path: RepoPath,
    },
    /// Only the server constructs this after validating the base Step/Tree.
    /// Grants apply to this path, not implicitly to its descendants or aliases.
    ScopedPath {
        space_id: SpaceId,
        base_step_id: StepId,
        root_tree_id: TreeId,
        repo_path: RepoPath,
    },
    /// Created only after canonical Step/Tree traversal validates the exact leaf.
    ContentPath {
        space_id: SpaceId,
        step_id: StepId,
        root_tree_id: TreeId,
        repo_path: RepoPath,
        content_id: String,
    },
    Product {
        space_id: SpaceId,
        product: ProductRoot,
    },
    Event {
        space_id: SpaceId,
        event_kind: String,
    },
}

impl AuthorizationTarget {
    pub fn space_id(&self) -> &SpaceId {
        match self {
            Self::Space(space_id)
            | Self::Object { space_id, .. }
            | Self::Path { space_id, .. }
            | Self::ScopedPath { space_id, .. }
            | Self::ContentPath { space_id, .. }
            | Self::Product { space_id, .. }
            | Self::Event { space_id, .. } => space_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationCheck {
    pub principal: PrincipalContext,
    pub action: V3Action,
    pub target: AuthorizationTarget,
    pub policy_set_id: ObjectId,
    pub authorization_epoch: u64,
}

impl AuthorizationCheck {
    /// The same check for another target.
    pub(crate) fn at(&self, target: AuthorizationTarget) -> Self {
        Self {
            target,
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationDecision {
    pub allowed: bool,
    pub reason_code: String,
    pub content_restricted: bool,
}

impl AuthorizationDecision {
    pub fn deny(reason_code: impl Into<String>) -> Self {
        Self {
            allowed: false,
            reason_code: reason_code.into(),
            content_restricted: false,
        }
    }

    pub fn allow(reason_code: impl Into<String>) -> Self {
        Self {
            allowed: true,
            reason_code: reason_code.into(),
            content_restricted: false,
        }
    }
}

#[async_trait]
pub trait PolicyAuthorizer: Send + Sync {
    async fn authorize(&self, check: &AuthorizationCheck) -> V3StoreResult<AuthorizationDecision>;

    /// Several checks of one principal, Space and policy epoch, in their order.
    async fn authorize_all(
        &self,
        checks: &[AuthorizationCheck],
    ) -> V3StoreResult<Vec<AuthorizationDecision>> {
        let mut decisions = Vec::with_capacity(checks.len());
        for check in checks {
            decisions.push(self.authorize(check).await?);
        }
        Ok(decisions)
    }

    /// Equality means two restricted principals have the same complete read
    /// permission footprint in this policy. None is deliberately non-shareable.
    async fn read_visibility_fingerprint(
        &self,
        _check: &AuthorizationCheck,
    ) -> V3StoreResult<Option<String>> {
        Ok(None)
    }
}

pub(crate) fn require_allowed(decision: AuthorizationDecision) -> V3StoreResult<()> {
    if decision.allowed {
        Ok(())
    } else {
        Err(V3StoreError::InvalidCapability)
    }
}
