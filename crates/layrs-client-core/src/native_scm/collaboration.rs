//! Typed collaboration requests shared by interactive clients.
use super::remote::{is_plain, RemoteResult};
use super::{NativeRemote, NativeRemoteError};
use layrs_core::scm::{
    LayerId, ObjectId, ReleaseId, ReleasePublicationId, RepoPath, SpaceId, StepId,
};
use layrs_sync::v3::PrincipalId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublishedHistoryFilter {
    pub actor_id: Option<layrs_core::scm::ActorId>,
    pub since: Option<layrs_core::scm::Timestamp>,
    pub until: Option<layrs_core::scm::Timestamp>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReviewProposal {
    pub idempotency_key: String,
    pub layer_id: LayerId,
    pub proposed_step_id: StepId,
    pub title: String,
    pub participants: Vec<PrincipalId>,
    pub expected_version: u32,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReviewAnchor {
    pub path: RepoPath,
    pub start_line: u32,
    pub end_line: u32,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Comment,
    Approve,
    RequestChanges,
    Close,
    Reopen,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReviewAction {
    pub idempotency_key: String,
    pub version: u32,
    pub action: ReviewDecision,
    pub body: String,
    pub anchor: Option<ReviewAnchor>,
    pub reply_to: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CancelRunRequest {
    pub idempotency_key: String,
    pub reason: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CorrectCommentRequest {
    pub idempotency_key: String,
    pub version: u32,
    pub expected_revision: u32,
    pub body: String,
    pub reason: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum CollaborationCommand {
    ProjectionContext,
    ProjectionPage {
        step_id: StepId,
        expected_policy_set_id: ObjectId,
        expected_authorization_epoch: u64,
        cursor: Option<String>,
        limit: u16,
    },
    StepHistory {
        anchor: StepId,
        cursor: Option<String>,
        limit: u16,
        #[serde(default)]
        path: Option<RepoPath>,
        #[serde(default)]
        filter: PublishedHistoryFilter,
    },
    ListReleases,
    ReleasePublications {
        release: ReleaseId,
    },
    PublishRelease {
        release: ReleaseId,
        request: PublishReleaseRequest,
    },
    RevokeRelease {
        release: ReleaseId,
        publication: ReleasePublicationId,
        request: RevokeReleaseRequest,
    },
    Compare {
        before: StepId,
        after: StepId,
    },
    RunDetail {
        run: String,
    },
    CancelRun {
        run: String,
        request: CancelRunRequest,
    },
    CorrectComment {
        review: String,
        comment: String,
        request: CorrectCommentRequest,
    },
    ListReviews,
    ListReviewsPage {
        cursor: Option<String>,
        limit: u16,
    },
    Review {
        review: String,
    },
    Propose {
        review: Option<String>,
        request: ReviewProposal,
    },
    Decide {
        review: String,
        request: ReviewAction,
    },
    ListRuns,
    ListRunsPage {
        cursor: Option<String>,
        limit: u16,
    },
    Protection {
        layer: LayerId,
    },
}
impl NativeRemote {
    pub fn collaborate(
        &self,
        space: &SpaceId,
        command: CollaborationCommand,
    ) -> RemoteResult<Value> {
        use CollaborationCommand::*;
        let base = format!("v3/spaces/{space}");
        match command {
            ProjectionContext => Ok(serde_json::to_value(self.bootstrap(space)?)?),
            ProjectionPage {
                step_id,
                expected_policy_set_id,
                expected_authorization_epoch,
                cursor,
                limit,
            } => {
                let request = layrs_sync::v3::ProjectionPageRequest {
                    step_id,
                    expected_policy_set_id,
                    expected_authorization_epoch,
                    cursor,
                    limit,
                };
                Ok(serde_json::to_value(
                    self.projection_page(space, &request)?,
                )?)
            }
            ListReleases => self.get(&format!("{base}/releases")),
            ReleasePublications { release } => {
                self.get(&format!("{base}/releases/{release}/publications"))
            }
            PublishRelease { release, request } => {
                check_key(&request.request_id)?;
                self.post(&format!("{base}/releases/{release}/publications"), &request)
            }
            RevokeRelease {
                release,
                publication,
                request,
            } => {
                check_key(&request.request_id)?;
                check_text(&request.reason, REASON, "invalid revocation reason")?;
                let path = format!("{base}/releases/{release}/publications/{publication}/revoke");
                self.post(&path, &request)
            }
            StepHistory {
                anchor,
                cursor,
                limit,
                path,
                filter,
            } => {
                if !PAGE.contains(&limit) || cursor.as_ref().is_some_and(|c| c.len() > 4096) {
                    return Err(invalid("invalid history page"));
                }
                self.post(
                    &format!("{base}/history"),
                    &json!({"anchor":anchor,"cursor":cursor,"limit":limit,"path":path,"filter":filter}),
                )
            }
            Compare { before, after } => self.post(
                &format!("{base}/compare"),
                &json!({"before":before,"after":after}),
            ),
            RunDetail { run } => self.get(&format!("{base}/runs/{}", segment(&run)?)),
            CancelRun { run, request } => {
                check_key(&request.idempotency_key)?;
                check_text(&request.reason, REASON, "invalid cancellation reason")?;
                self.post(&format!("{base}/runs/{}/cancel", segment(&run)?), &request)
            }
            ListRuns => self.get(&format!("{base}/runs")),
            ListRunsPage { cursor, limit } => {
                let page = page(cursor, limit).ok_or(invalid("invalid run page"))?;
                self.get(&format!("{base}/runs?{page}"))
            }
            ListReviews => self.get(&format!("{base}/reviews")),
            ListReviewsPage { cursor, limit } => {
                let page = page(cursor, limit).ok_or(invalid("invalid review page"))?;
                self.get(&format!("{base}/reviews?{page}"))
            }
            Review { review } => self.get(&format!("{base}/reviews/{}", segment(&review)?)),
            Propose { review, request } => {
                request.check()?;
                let path = match review {
                    Some(review) => format!("{base}/reviews/{}/versions", segment(&review)?),
                    None => format!("{base}/reviews"),
                };
                self.post(&path, &request)
            }
            Decide { review, request } => {
                request.check()?;
                let path = format!("{base}/reviews/{}/actions", segment(&review)?);
                self.post(&path, &request)
            }
            CorrectComment {
                review,
                comment,
                request,
            } => {
                request.check()?;
                let (review, comment) = (segment(&review)?, segment(&comment)?);
                let path = format!("{base}/reviews/{review}/actions/{comment}/corrections");
                self.post(&path, &request)
            }
            Protection { layer } => self.get(&format!("{base}/layers/{layer}/protection")),
        }
    }
}

/// Bounds mirrored from the server, which enforces them as well.
const PAGE: std::ops::RangeInclusive<u16> = 1..=100;
const REASON: usize = 4096;
const BODY: usize = 64 * 1024;

impl ReviewProposal {
    fn check(&self) -> RemoteResult<()> {
        check_key(&self.idempotency_key)?;
        if self.title.trim().is_empty()
            || self.title.len() > 1024
            || self.participants.len() > 100
            || self.expected_version > 10000
        {
            return Err(invalid("invalid review proposal"));
        }
        Ok(())
    }
}
impl ReviewAction {
    fn check(&self) -> RemoteResult<()> {
        check_key(&self.idempotency_key)?;
        if self.version == 0 || self.version > 10000 || self.body.len() > BODY {
            return Err(invalid("invalid review action"));
        }
        if self.anchor.as_ref().is_some_and(|anchor| {
            anchor.start_line == 0
                || anchor.end_line < anchor.start_line
                || anchor.end_line > 2_000_000
                || anchor.end_line - anchor.start_line > 10000
        }) {
            return Err(invalid("invalid review anchor"));
        }
        Ok(())
    }
}
impl CorrectCommentRequest {
    fn check(&self) -> RemoteResult<()> {
        const REFUSAL: &str = "invalid comment correction";
        check_key(&self.idempotency_key)?;
        if self.version == 0 || self.version > 10001 || self.expected_revision >= 100 {
            return Err(invalid(REFUSAL));
        }
        check_text(&self.body, BODY, REFUSAL)?;
        check_text(&self.reason, REASON, REFUSAL)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublishReleaseRequest {
    pub request_id: String,
    pub expected_last_event_id: Option<ObjectId>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RevokeReleaseRequest {
    pub request_id: String,
    pub expected_last_event_id: Option<ObjectId>,
    pub reason: String,
}
fn segment(value: &str) -> RemoteResult<&str> {
    if !is_plain(value, 1..=160, b"_:-") {
        return Err(invalid("invalid collaboration identifier"));
    }
    Ok(value)
}
/// The query of one page, unless its bounds or its cursor are refused.
fn page(cursor: Option<String>, limit: u16) -> Option<String> {
    let opaque = |cursor: &String| is_plain(cursor, 1..=1024, b"_-");
    if !PAGE.contains(&limit) || !cursor.as_ref().is_none_or(opaque) {
        return None;
    }
    let cursor = cursor.map_or_else(String::new, |cursor| format!("&cursor={cursor}"));
    Some(format!("limit={limit}{cursor}"))
}
fn check_text(text: &str, limit: usize, refusal: &'static str) -> RemoteResult<()> {
    if text.trim().is_empty() || text.len() > limit || text.contains('\0') {
        return Err(invalid(refusal));
    }
    Ok(())
}
fn check_key(value: &str) -> RemoteResult<()> {
    if !is_plain(value, 16..=128, b"_.:-") {
        return Err(invalid("invalid idempotency key"));
    }
    Ok(())
}
fn invalid(message: &'static str) -> NativeRemoteError {
    NativeRemoteError::Invalid(message)
}
