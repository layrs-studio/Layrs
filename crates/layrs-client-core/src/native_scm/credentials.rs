//! Shared CLI/Desktop remote actions. Secrets live only in the user's
//! `SecretStore` and process memory. Authentication responses omit bearer/device codes;
//! explicit administration can return newly issued service/webhook secrets once.
use super::remote::{is_digest, is_plain};
use super::{
    transfer_control, NativeClientError, NativeDevicePoll, NativeRemote, NativeRemoteError,
    NativeWorkspace, ReceiveReport,
};
use crate::secret_store::{OsSecretStore, SecretStore, SecretStoreError};
use layrs_core::scm::{LayerId, ObjectId, SpaceId, StepId};
use layrs_store_local::projection::{ProjectionStore, ProjectionStoreError};
use layrs_sync::v3::LayerMutationMode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
#[path = "projection_commands.rs"]
mod projection;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeRemoteRequest {
    pub origin: String,
    pub ca_pem: Option<String>,
    #[serde(default)]
    pub expected_principal_id: Option<String>,
    pub action: NativeRemoteAction,
}

#[derive(Deserialize, Serialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
// Content ids are inline (71 bytes, no allocation per copy): actions naming
// several of them outweigh the bare ones of this short-lived request.
#[allow(clippy::large_enum_variant)]
pub enum NativeRemoteAction {
    StartLogin,
    PollLogin,
    Whoami,
    ListContexts,
    CreateOrganisation {
        request: Value,
    },
    CreateProject {
        request: Value,
    },
    /// One page of the Spaces this principal may open (`GET /v3/spaces`).
    /// Independent of the local checkout; `root` is ignored.
    ListSpaces {
        #[serde(default)]
        limit: Option<u16>,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default)]
        context_id: Option<String>,
    },
    /// UI capability hint for one Space (`GET /v3/spaces/:space/capabilities`).
    SpaceCapabilities {
        space: SpaceId,
    },
    Logout,
    Provision {
        workspace: String,
        slug: String,
        #[serde(default)]
        context_id: Option<String>,
        #[serde(default)]
        expected_space: Option<SpaceId>,
    },
    Publish {
        #[serde(default)]
        integrate: bool,
    },
    PublishCandidates,
    PublishCancellable {
        #[serde(default)]
        integrate: bool,
        transfer_id: String,
    },
    PublishCandidatesCancellable {
        transfer_id: String,
    },
    Receive,
    ReceiveCancellable {
        transfer_id: String,
    },
    CloneCancellable {
        space: SpaceId,
        name: String,
        transfer_id: String,
    },
    InspectCloneDestination {
        #[serde(default)]
        space: Option<SpaceId>,
        #[serde(default)]
        context_id: Option<String>,
    },
    LinkExisting {
        space: SpaceId,
    },
    PrepareExistingPublication {
        space: SpaceId,
        context_id: String,
    },
    CloneProjection {
        space: SpaceId,
        step: StepId,
    },
    CloneProjectionSelected {
        space: SpaceId,
        step: StepId,
        selection: layrs_core::projection::ProjectionSelection,
    },
    /// Selection contains additions; existing intent is retained atomically.
    ExpandProjectionSelection {
        expected_generation: u64,
        selection: layrs_core::projection::ProjectionSelection,
    },
    ObserveProjectionVersion {
        expected_generation: u64,
        step: StepId,
        paths: Vec<layrs_core::scm::RepoPath>,
    },
    PrepareProjectionOffline {
        expected_generation: u64,
        request: layrs_core::projection::AvailabilityRequest,
    },
    ResumeProjectionOffline {
        expected_generation: u64,
        preparation_id: String,
    },
    PublishProjection {
        patch_id: u64,
        layer_id: LayerId,
    },
    PublishProjectionCandidate {
        patch_id: u64,
        layer_id: LayerId,
    },
    ScopedReview {
        command: super::remote::ScopedReviewCommand,
    },
    ReceiveProjection {
        layer_id: LayerId,
    },
    PreviewProjectionRebase {
        patch_id: u64,
        layer_id: LayerId,
    },
    PreviewProjectionHistoricalRestore {
        patch_id: u64,
        layer_id: LayerId,
        selection: super::remote::ProjectionHistoricalSelection,
    },
    ApplyProjectionRebase {
        preview: Box<super::remote::NativeProjectionRebasePreview>,
        choices: std::collections::BTreeMap<
            layrs_core::scm::RepoPath,
            super::remote::ProjectionMergeChoice,
        >,
    },
    MigrateProjection {
        destination: String,
        layer_id: LayerId,
    },
    PreviewProjectionNamespace {
        expected_generation: u64,
        mutation: super::NativeProjectionNamespaceMutation,
    },
    ApplyProjectionNamespace {
        preview: Box<super::NativeProjectionNamespacePreview>,
    },
    PreviewProjectionDirectoryMove {
        expected_generation: u64,
        source: layrs_core::scm::RepoPath,
        destination: layrs_core::scm::RepoPath,
    },
    ApplyProjectionDirectoryMove {
        preview: Box<super::remote::NativeProjectionDirectoryPreview>,
    },
    PreviewProjectionRestore {
        expected_generation: u64,
        source: layrs_store_local::projection::RestoreSource,
    },
    ApplyProjectionRestore {
        preview: Box<super::remote::NativeProjectionRestorePreview>,
    },
    CancelTransfer {
        transfer_id: String,
    },
    PreviewChoose {
        layer: LayerId,
        chosen_heads: Vec<StepId>,
        reason: String,
    },
    ApplyChoose {
        preview: Box<super::NativeChoosePreview>,
    },
    PreviewPolicy {
        policy_set_id: ObjectId,
    },
    PreviewPolicyRules {
        rules: serde_json::Value,
    },
    PreviewReplacePolicyRules {
        policy_id: layrs_sync::v3::PolicyId,
        rules: serde_json::Value,
    },
    ReadPolicyRules {},
    ReadPendingPolicy {},
    ApplyPolicy {
        preview: Box<super::NativePolicyPreview>,
    },
    ObserveStep {
        step: StepId,
        observed_at: layrs_core::scm::Timestamp,
        reason: layrs_core::scm::CaptureReason,
        idempotency_key: layrs_sync::v3::IdempotencyKey,
    },
    ReadFile {
        step: StepId,
        path: layrs_core::scm::RepoPath,
        output: std::path::PathBuf,
    },
    Clone {
        space: SpaceId,
        name: String,
    },
    Collaboration {
        command: super::CollaborationCommand,
    },
    /// Newly issued service/webhook secrets are returned once to the explicit
    /// administration screen; callers must not persist or log the response.
    Administration {
        command: super::AdministrationCommand,
    },
}

pub fn execute_remote(
    root: impl AsRef<Path>,
    request: NativeRemoteRequest,
) -> Result<Value, String> {
    execute_remote_with_store(root.as_ref(), request, &OsSecretStore::new())
}

fn execute_remote_with_store(
    root: &Path,
    request: NativeRemoteRequest,
    secrets: &impl SecretStore,
) -> Result<Value, String> {
    dispatch(root, request, secrets).map_err(|refusal| refusal.0)
}

/// Why an action failed, in the words that the CLI and the Desktop show.
#[derive(Debug)]
struct Refusal(String);
type Answer = Result<Value, Refusal>;

impl From<NativeRemoteError> for Refusal {
    fn from(error: NativeRemoteError) -> Self {
        Self(format!("{}: {error}", error.code()))
    }
}
impl From<NativeClientError> for Refusal {
    fn from(error: NativeClientError) -> Self {
        Self(format!("{}: {error}", error.code()))
    }
}
impl From<SecretStoreError> for Refusal {
    fn from(error: SecretStoreError) -> Self {
        Self(error.to_string())
    }
}
impl From<ProjectionStoreError> for Refusal {
    fn from(error: ProjectionStoreError) -> Self {
        Self(error.to_string())
    }
}
impl From<&str> for Refusal {
    fn from(message: &str) -> Self {
        Self(message.into())
    }
}

fn answer(value: impl Serialize) -> Answer {
    serde_json::to_value(value).map_err(|_| "remote answer has no JSON form".into())
}

fn cloned(workspace: &NativeWorkspace) -> Answer {
    let state = workspace.state()?;
    Ok(json!({"status":"cloned","conflicted":state.conflicted(),"state":state}))
}

/// What a receive did, and what it left to do.
fn received(workspace: &NativeWorkspace, report: &ReceiveReport) -> Answer {
    let state = workspace.state()?;
    let mut received = json!(report);
    received["divergentLayers"] = json!(state.divergent_layers());
    Ok(json!({"received":received,"conflicted":state.conflicted()}))
}

fn dispatch(root: &Path, request: NativeRemoteRequest, secrets: &impl SecretStore) -> Answer {
    validate_offline_action(&request.action)?;
    let ca = request.ca_pem.as_deref().map(str::as_bytes);
    let server = NativeRemote::unauthenticated(&request.origin, ca)?;
    let login = Login::new(secrets, server.origin());
    match request.action {
        NativeRemoteAction::StartLogin => return login.start(&server),
        NativeRemoteAction::PollLogin => return login.poll(&server),
        _ => {}
    }
    let expected = request.expected_principal_id.as_deref();
    let token = login.token().map_err(|Refusal(message)| match expected {
        Some(_) => Refusal(format!("remote_identity_check_failed: {message}")),
        None => Refusal(message),
    })?;
    let remote = match ca {
        Some(ca) => NativeRemote::with_trusted_ca(server.origin(), &token, ca)?,
        None => NativeRemote::new(server.origin(), &token)?,
    };
    // The OS credential can change between the UI's session check and this
    // request (for example, another CLI login). Check the identity using the
    // exact token already captured for the operation, before dispatching it.
    if let Some(expected) = expected {
        let who = remote.whoami().map_err(|error| {
            let Refusal(message) = error.into();
            Refusal(format!("remote_identity_check_failed: {message}"))
        })?;
        if !principal_matches(expected, &who) {
            return Err(
                "remote_principal_changed: Recheck the Desktop session before continuing".into(),
            );
        }
    }
    let session = Session {
        root,
        remote,
        token,
        login,
    };
    session.execute(request.action)
}

/// The secrets kept for one server: the token of a session, and the code of a
/// login that waits for its confirmation.
struct Login<'a, S> {
    secrets: &'a S,
    key: String,
    device_key: String,
}

impl<'a, S: SecretStore> Login<'a, S> {
    fn new(secrets: &'a S, canonical_origin: &str) -> Self {
        let key = credential_key(canonical_origin);
        Self {
            secrets,
            device_key: format!("{key}:pending-device"),
            key,
        }
    }

    fn start(&self, server: &NativeRemote) -> Answer {
        let store = self.secrets.status(&self.device_key);
        if !store.available {
            return Err(Refusal(store.message));
        }
        let device = server.device_start("Layrs CLI / Desktop")?;
        self.secrets
            .set_token(&self.device_key, &device.device_code)?;
        Ok(json!({
            "status": "pending",
            "userCode": device.user_code,
            "verificationUri": device.verification_uri,
            "expiresIn": device.expires_in,
            "interval": device.interval
        }))
    }

    fn poll(&self, server: &NativeRemote) -> Answer {
        let code = self
            .secrets
            .get_token(&self.device_key)?
            .ok_or("No device login in progress for this server")?;
        match server.device_poll(&code)? {
            NativeDevicePoll::Pending { interval } => {
                Ok(json!({"status":"pending","interval":interval}))
            }
            NativeDevicePoll::Authorized(session) => {
                self.secrets.set_token(&self.key, &session.access_token)?;
                self.secrets.delete_token(&self.device_key)?;
                Ok(json!({
                    "status": "authorized",
                    "principalId": session.principal_id,
                    "expiresIn": session.expires_in,
                    "credentialStore": self.credential_store()
                }))
            }
        }
    }

    fn token(&self) -> Result<String, Refusal> {
        let token = self.secrets.get_token(&self.key)?;
        Ok(token.ok_or("Sign in to this server first with remote login")?)
    }

    fn forget(&self) -> Result<(), Refusal> {
        self.secrets.delete_token(&self.key)?;
        Ok(self.secrets.delete_token(&self.device_key)?)
    }

    /// Where the token is kept, so that a user knows when it is not encrypted.
    fn credential_store(&self) -> Value {
        let store = self.secrets.status(&self.key);
        json!({"provider": store.provider, "message": store.message})
    }
}

/// A signed-in user, who acts on the folder `root`.
struct Session<'a, S> {
    root: &'a Path,
    remote: NativeRemote,
    token: String,
    login: Login<'a, S>,
}

impl<S: SecretStore> Session<'_, S> {
    fn register(&self, transfer_id: &str) -> Result<transfer_control::Registration, Refusal> {
        let origin = self.remote.origin();
        let registration = transfer_control::register(transfer_id, origin, self.root, &self.token);
        Ok(registration?)
    }

    fn projection(&self) -> Result<ProjectionStore, Refusal> {
        ProjectionStore::open(self.root)
            .map_err(|error| Refusal(format!("projection_store_error: {error}")))
    }

    fn execute(&self, action: NativeRemoteAction) -> Answer {
        use NativeRemoteAction::*;
        let (root, remote) = (self.root, &self.remote);
        let checkout = || NativeWorkspace::discover(root);
        let mode = |integrate| {
            if integrate {
                LayerMutationMode::Integrate
            } else {
                LayerMutationMode::Advance
            }
        };
        match action {
            StartLogin | PollLogin => unreachable!("they come before the sign-in"),
            Whoami => {
                let mut who = remote.whoami()?;
                if let Some(who) = who.as_object_mut() {
                    who.insert("credentialStore".into(), self.login.credential_store());
                }
                Ok(who)
            }
            Logout => {
                // Keep the local credential if revocation fails so it can be retried.
                remote.logout()?;
                self.login.forget()?;
                Ok(json!({"status":"signedOut"}))
            }
            ListContexts => Ok(remote.list_contexts()?),
            CreateOrganisation { request } => Ok(remote.create_organisation(&request)?),
            CreateProject { request } => Ok(remote.create_project(&request)?),
            ListSpaces {
                limit,
                cursor,
                context_id,
            } => Ok(remote.list_spaces(limit, cursor.as_deref(), context_id.as_deref())?),
            SpaceCapabilities { space } => Ok(remote.space_capabilities(&space)?),
            Administration { command } => {
                let space = if command.needs_space() {
                    Some(NativeWorkspace::discover(root)?.state()?.space)
                } else {
                    None
                };
                Ok(remote.administer(space.as_ref().map(|space| space.id()), command)?)
            }
            InspectCloneDestination { space, context_id } => answer(
                remote.inspect_clone_destination(root, space.as_ref(), context_id.as_deref()),
            ),
            LinkExisting { space } => {
                Ok(json!({"status":"linked","state":remote.link_existing(root, &space)?}))
            }
            PrepareExistingPublication { space, context_id } => {
                let (state, context_id) =
                    remote.prepare_existing_publication(root, &space, &context_id)?;
                Ok(json!({
                    "status": "readyToPublish",
                    "localSpaceId": space,
                    "name": state.space.name(),
                    "contextId": context_id,
                    "state": state
                }))
            }
            Provision {
                workspace,
                slug,
                context_id,
                expected_space: Some(space),
            } => {
                let context =
                    context_id.ok_or("expectedSpace requires an explicit project context")?;
                let provisioned =
                    remote.provision_existing(root, &space, &context, &workspace, &slug)?;
                Ok(json!({"provisioned":provisioned}))
            }
            Clone { space, name } => {
                let workspace = remote.clone_into(root, &space, &name)?;
                cloned(&workspace)
            }
            CloneCancellable {
                space,
                name,
                transfer_id,
            } => {
                let transfer = self.register(&transfer_id)?;
                let workspace =
                    remote.clone_into_cancellable(root, &space, &name, &transfer.control)?;
                let mut answer = cloned(&workspace)?;
                answer["transferId"] = json!(transfer_id);
                Ok(answer)
            }
            CancelTransfer { transfer_id } => {
                let origin = remote.origin();
                let status = transfer_control::cancel(&transfer_id, origin, root, &self.token)?;
                Ok(json!({"transferId":transfer_id,"status":status}))
            }
            CloneProjection { space, step } => {
                let store = remote.clone_projection_into(root, &space, &step)?;
                Ok(json!({
                    "status": "projectionCloned",
                    "identity": store.identity(),
                    "projection": store.state()?
                }))
            }
            CloneProjectionSelected {
                space,
                step,
                selection,
            } => {
                let store =
                    remote.clone_projection_selected_into(root, &space, &step, &selection)?;
                projection::describe(&store, "projectionCloned")
            }
            ExpandProjectionSelection {
                expected_generation,
                selection,
            } => projection::expand(remote, &self.projection()?, expected_generation, &selection),
            ObserveProjectionVersion {
                expected_generation: generation,
                step,
                paths,
            } => {
                let store = self.projection()?;
                let version =
                    remote.observe_projection_version(&store, generation, &step, &paths)?;
                Ok(json!({"status":"projectionVersionObserved","version":version}))
            }
            PrepareProjectionOffline {
                expected_generation: generation,
                request,
            } => {
                let store = self.projection()?;
                let preparation =
                    remote.prepare_projection_offline(&store, generation, &request)?;
                Ok(json!({"status":"projectionOfflinePrepared","preparation":preparation}))
            }
            ResumeProjectionOffline {
                expected_generation: generation,
                preparation_id: id,
            } => {
                let preparation =
                    remote.resume_projection_offline(&self.projection()?, generation, &id)?;
                Ok(json!({"status":"projectionOfflinePrepared","preparation":preparation}))
            }
            PublishProjection { patch_id, layer_id } => {
                answer(remote.publish_projection(&self.projection()?, patch_id, &layer_id)?)
            }
            PublishProjectionCandidate { patch_id, layer_id } => answer(
                remote.publish_projection_candidate(&self.projection()?, patch_id, &layer_id)?,
            ),
            ScopedReview { command } => {
                let store = self.projection()?;
                remote.require_owner(&store)?;
                Ok(remote.scoped_review(&store.identity().space_id, &command)?)
            }
            PreviewProjectionHistoricalRestore {
                patch_id,
                layer_id,
                selection,
            } => answer(remote.preview_projection_historical_restore(
                &self.projection()?,
                patch_id,
                &layer_id,
                &selection,
            )?),
            PreviewProjectionRebase { patch_id, layer_id } => answer(
                remote.preview_projection_rebase(&self.projection()?, patch_id, &layer_id)?,
            ),
            ApplyProjectionRebase { preview, choices } => {
                answer(remote.apply_projection_rebase(&self.projection()?, &preview, &choices)?)
            }
            ReceiveProjection { layer_id } => {
                answer(remote.receive_projection(&self.projection()?, &layer_id)?)
            }
            MigrateProjection {
                destination,
                layer_id,
            } => answer(remote.migrate_projection_into(
                &NativeWorkspace::discover(root)?,
                Path::new(&destination),
                &layer_id,
            )?),
            PreviewProjectionNamespace {
                expected_generation: generation,
                mutation,
            } => answer(remote.preview_projection_namespace(
                &self.projection()?,
                generation,
                &mutation,
            )?),
            ApplyProjectionNamespace { preview } => {
                answer(remote.apply_projection_namespace(&self.projection()?, &preview)?)
            }
            PreviewProjectionDirectoryMove {
                expected_generation: generation,
                source,
                destination,
            } => answer(remote.preview_projection_directory_move(
                &self.projection()?,
                generation,
                &source,
                &destination,
            )?),
            ApplyProjectionDirectoryMove { preview } => {
                answer(remote.apply_projection_directory_move(&self.projection()?, &preview)?)
            }
            PreviewProjectionRestore {
                expected_generation: generation,
                source,
            } => answer(remote.preview_projection_restore(
                &self.projection()?,
                generation,
                &source,
            )?),
            ApplyProjectionRestore { preview } => {
                answer(remote.apply_projection_restore(&self.projection()?, &preview)?)
            }
            Provision {
                workspace: team,
                slug,
                context_id,
                expected_space: None,
            } => {
                let provisioned =
                    remote.provision(&checkout()?, &team, &slug, context_id.as_deref())?;
                Ok(json!({"provisioned":provisioned}))
            }
            Publish { integrate } => {
                Ok(json!({"receipt":remote.publish(&checkout()?, mode(integrate))?}))
            }
            PublishCandidates => Ok(json!({"receipt":remote.publish_candidates(&checkout()?)?})),
            PublishCancellable {
                integrate,
                transfer_id,
            } => {
                let transfer = self.register(&transfer_id)?;
                let receipt =
                    remote.publish_cancellable(&checkout()?, mode(integrate), &transfer.control)?;
                Ok(json!({"transferId":transfer_id,"receipt":receipt}))
            }
            PublishCandidatesCancellable { transfer_id } => {
                let transfer = self.register(&transfer_id)?;
                let receipt =
                    remote.publish_candidates_cancellable(&checkout()?, &transfer.control)?;
                Ok(json!({"transferId":transfer_id,"receipt":receipt}))
            }
            Receive => {
                let workspace = checkout()?;
                let report = remote.receive(&workspace)?;
                received(&workspace, &report)
            }
            ReceiveCancellable { transfer_id } => {
                let transfer = self.register(&transfer_id)?;
                let workspace = checkout()?;
                let report = remote.receive_cancellable(&workspace, &transfer.control)?;
                let mut answer = received(&workspace, &report)?;
                answer["transferId"] = json!(transfer_id);
                Ok(answer)
            }
            PreviewChoose {
                layer,
                chosen_heads,
                reason,
            } => {
                let space = remote.choose_bound_space(&checkout()?)?;
                let preview = remote.preview_choose(&space, &layer, &chosen_heads, &reason)?;
                Ok(json!({"preview":preview}))
            }
            ApplyChoose { preview } => {
                if remote.choose_bound_space(&checkout()?)? != preview.space_id {
                    return Err("choose preview belongs to another workspace Space".into());
                }
                Ok(json!({"receipt":remote.apply_choose(&preview)?}))
            }
            PreviewPolicy { policy_set_id } => {
                Ok(json!({"preview":remote.preview_stored_policy(&checkout()?, &policy_set_id)?}))
            }
            PreviewPolicyRules { rules } => {
                let rules = rules.to_string();
                Ok(json!({"preview":remote.preview_policy_rules(&checkout()?, rules.as_bytes())?}))
            }
            PreviewReplacePolicyRules { policy_id, rules } => {
                let rules = rules.to_string();
                let preview = remote.preview_replace_policy_rules(
                    &checkout()?,
                    &policy_id,
                    rules.as_bytes(),
                )?;
                Ok(json!({"preview":preview}))
            }
            ReadPolicyRules {} => answer(remote.read_policy_rules(&checkout()?)?),
            ReadPendingPolicy {} => {
                Ok(json!({"preview":remote.pending_policy_preview(&checkout()?)?}))
            }
            ApplyPolicy { preview } => {
                Ok(json!({"receipt":remote.apply_policy_preview(&checkout()?, &preview)?}))
            }
            ObserveStep {
                step,
                observed_at,
                reason,
                idempotency_key: key,
            } => {
                let receipt =
                    remote.publish_observation(&checkout()?, &step, &observed_at, reason, &key)?;
                Ok(json!({"receipt":receipt}))
            }
            ReadFile { step, path, output } => {
                let (file, length) =
                    remote.download_remote_file(&checkout()?, &step, &path, &output)?;
                Ok(json!({
                    "fileId": file,
                    "stepId": step,
                    "path": path,
                    "output": output,
                    "byteLength": length
                }))
            }
            Collaboration { command } => {
                Ok(remote.collaborate(checkout()?.state()?.space.id(), command)?)
            }
        }
    }
}

fn validate_offline_action(action: &NativeRemoteAction) -> Result<(), Refusal> {
    use layrs_core::projection::ProjectionVersion;
    let generation = match action {
        NativeRemoteAction::ObserveProjectionVersion {
            expected_generation,
            paths,
            ..
        } => {
            if paths.is_empty() || paths.len() > 1024 || paths.windows(2).any(|p| p[0] >= p[1]) {
                return Err("offline observation requires 1..1024 sorted unique paths".into());
            }
            expected_generation
        }
        NativeRemoteAction::PrepareProjectionOffline {
            expected_generation,
            request,
        } => {
            request.validate().map_err(|e| Refusal(e.to_string()))?;
            for version in std::iter::once(&request.version).chain(request.other.as_ref()) {
                let digest = match version {
                    ProjectionVersion::Generation {
                        generation, digest, ..
                    } => {
                        if *generation > i64::MAX as u64 {
                            return Err("version generation exceeds bound".into());
                        }
                        digest
                    }
                    ProjectionVersion::Capture {
                        sequence, digest, ..
                    } => {
                        if *sequence == 0 || *sequence > i64::MAX as u64 {
                            return Err("capture sequence exceeds bound".into());
                        }
                        digest
                    }
                    ProjectionVersion::Remote {
                        observation_digest, ..
                    } => observation_digest,
                };
                if matches!(version, ProjectionVersion::Capture { .. }) {
                    ObjectId::parse(digest).map_err(|e| Refusal(e.to_string()))?;
                } else if !is_digest(digest, "") {
                    return Err("invalid projection metadata digest".into());
                }
            }
            expected_generation
        }
        NativeRemoteAction::ResumeProjectionOffline {
            expected_generation,
            preparation_id,
        } => {
            if !is_plain(preparation_id, 1..=128, b"-") {
                return Err("invalid offline preparation ID".into());
            }
            expected_generation
        }
        _ => return Ok(()),
    };
    if *generation > i64::MAX as u64 {
        return Err("expected projection generation exceeds bound".into());
    }
    Ok(())
}

fn credential_key(canonical_origin: &str) -> String {
    format!(
        "native-v3:{}",
        blake3::hash(canonical_origin.as_bytes()).to_hex()
    )
}

fn principal_matches(expected: &str, who: &Value) -> bool {
    !expected.is_empty() && who["principal_id"].as_str() == Some(expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct NoCredential;
    impl SecretStore for NoCredential {
        fn status(&self, _: &str) -> crate::secret_store::SecretStoreStatus {
            crate::secret_store::SecretStoreStatus {
                available: true,
                provider: "test",
                message: String::new(),
            }
        }
        fn set_token(&self, _: &str, _: &str) -> Result<(), crate::secret_store::SecretStoreError> {
            unreachable!()
        }
        fn get_token(
            &self,
            _: &str,
        ) -> Result<Option<String>, crate::secret_store::SecretStoreError> {
            Ok(None)
        }
        fn delete_token(&self, _: &str) -> Result<(), crate::secret_store::SecretStoreError> {
            unreachable!()
        }
    }

    #[test]
    fn missing_rotated_credential_is_rejected_before_any_remote_action() {
        let request: NativeRemoteRequest = serde_json::from_value(json!({
            "origin": "https://example.com", "caPem": null,
            "expectedPrincipalId": "principal:alice", "action": {"action": "administration", "command": {"action": "listAccounts"}}
        })).unwrap();
        let error = execute_remote_with_store(Path::new("."), request, &NoCredential).unwrap_err();
        assert!(error.starts_with("remote_identity_check_failed: Sign in"));
    }
    #[test]
    fn a_local_failure_keeps_its_code() {
        let direct = Refusal::from(NativeClientError::NeedsRepair).0;
        let remote = Refusal::from(NativeRemoteError::Local(NativeClientError::NeedsRepair)).0;
        assert!(direct.starts_with("worktree_needs_repair: "), "{direct}");
        assert_eq!(remote, direct);
    }
    #[test]
    fn expected_principal_rejects_a_rotated_credential_identity() {
        let request: NativeRemoteRequest = serde_json::from_value(json!({
            "origin": "https://example.com", "caPem": null,
            "expectedPrincipalId": "principal:alice", "action": {"action": "administration", "command": {"action": "listAccounts"}}
        })).unwrap();
        assert_eq!(
            request.expected_principal_id.as_deref(),
            Some("principal:alice")
        );
        assert!(principal_matches(
            "principal:alice",
            &json!({"principal_id":"principal:alice"})
        ));
        assert!(!principal_matches(
            "principal:alice",
            &json!({"principal_id":"principal:bob"})
        ));
        assert!(!principal_matches("principal:alice", &json!({})));
        assert!(!principal_matches("", &json!({"principal_id":""})));
    }
    #[test]
    fn offline_remote_actions_are_explicit_and_strict_before_credentials() {
        let id = format!("blake3:{}", "a".repeat(64));
        let version = json!({"kind":"generation","worktreeId":"worktree:test","generation":0,"digest":"a".repeat(64)});
        let request = json!({"version":version,"other":null,"paths":["a.txt"],"operation":"read"});
        for value in [
            json!({"action":"observeProjectionVersion","expectedGeneration":0,"step":id,"paths":["a.txt"]}),
            json!({"action":"prepareProjectionOffline","expectedGeneration":0,"request":request}),
            json!({"action":"resumeProjectionOffline","expectedGeneration":0,"preparationId":"123-456"}),
        ] {
            let action: NativeRemoteAction = serde_json::from_value(value.clone()).unwrap();
            validate_offline_action(&action).unwrap();
            assert_eq!(serde_json::to_value(action).unwrap(), value);
        }
        for value in [
            json!({"action":"observeProjectionVersion","expectedGeneration":0,"step":id,"paths":[]}),
            json!({"action":"observeProjectionVersion","expectedGeneration":0,"step":id,"paths":["b","a"]}),
            json!({"action":"resumeProjectionOffline","expectedGeneration":0,"preparationId":"../other"}),
            json!({"action":"prepareProjectionOffline","expectedGeneration":u64::MAX,"request":request}),
        ] {
            let action: NativeRemoteAction = serde_json::from_value(value).unwrap();
            assert!(validate_offline_action(&action).is_err());
        }
        for value in [
            json!({"action":"prepareProjectionOffline","expectedGeneration":0,"request":request,"implicit":true}),
            json!({"action":"resumeProjectionOffline","preparationId":"123"}),
            json!({"action":"observeProjectionVersion","expectedGeneration":0,"step":id,"paths":["../escape"]}),
        ] {
            assert!(serde_json::from_value::<NativeRemoteAction>(value).is_err());
        }
    }
    #[test]
    fn publication_cancellation_actions_require_a_scoped_transfer_id() {
        let publish: NativeRemoteAction = serde_json::from_value(
            json!({"action":"publishCancellable","transferId":"fixture-transfer-1234"}),
        )
        .unwrap();
        assert!(matches!(
            publish,
            NativeRemoteAction::PublishCancellable {
                integrate: false,
                ..
            }
        ));
        let candidates: NativeRemoteAction = serde_json::from_value(
            json!({"action":"publishCandidatesCancellable","transferId":"fixture-transfer-1234"}),
        )
        .unwrap();
        assert!(matches!(
            candidates,
            NativeRemoteAction::PublishCandidatesCancellable { .. }
        ));
        assert!(serde_json::from_value::<NativeRemoteAction>(
            json!({"action":"publishCancellable"})
        )
        .is_err());
    }
    #[test]
    fn catalog_actions_decode_with_optional_page_and_exact_space() {
        let first: NativeRemoteAction =
            serde_json::from_value(json!({"action":"listSpaces"})).unwrap();
        assert!(matches!(
            first,
            NativeRemoteAction::ListSpaces {
                limit: None,
                cursor: None,
                context_id: None
            }
        ));
        let next: NativeRemoteAction =
            serde_json::from_value(json!({"action":"listSpaces","limit":20,"cursor":"c2VhbGVk"}))
                .unwrap();
        assert!(matches!(
            next,
            NativeRemoteAction::ListSpaces {
                limit: Some(20),
                cursor: Some(_),
                context_id: None
            }
        ));
        let capabilities: NativeRemoteAction =
            serde_json::from_value(json!({"action":"spaceCapabilities","space":"space:fixture"}))
                .unwrap();
        assert!(matches!(
            capabilities,
            NativeRemoteAction::SpaceCapabilities { .. }
        ));
        for invalid in [
            json!({"action":"listSpaces","offset":3}),
            json!({"action":"spaceCapabilities"}),
            json!({"action":"spaceCapabilities","space":"not-a-space"}),
        ] {
            assert!(serde_json::from_value::<NativeRemoteAction>(invalid).is_err());
        }
    }
    #[test]
    fn catalog_page_arguments_are_bounded_before_any_request() {
        let remote = NativeRemote::new("https://example.invalid", "fixture-token").unwrap();
        for (limit, cursor) in [
            (Some(0), None),
            (Some(101), None),
            (None, Some("")),
            (None, Some("has space")),
            (None, Some("a&limit=1")),
        ] {
            assert!(matches!(
                remote.list_spaces(limit, cursor, None),
                Err(super::super::NativeRemoteError::Invalid(_))
            ));
        }
        let too_long = "A".repeat(2049);
        assert!(remote.list_spaces(None, Some(&too_long), None).is_err());
        for context in [
            "workspace:",
            "space:wrong",
            "workspace:a&contextId=b",
            "workspace:a/b",
            "workspace:a?limit=1",
        ] {
            assert!(matches!(
                remote.list_spaces(None, None, Some(context)),
                Err(super::super::NativeRemoteError::Invalid(_))
            ));
        }
    }
    #[test]
    fn credentials_are_scoped_to_the_exact_canonical_origin() {
        let a = NativeRemote::unauthenticated("https://example.com", None).unwrap();
        let b = NativeRemote::unauthenticated("https://EXAMPLE.com:443/", None).unwrap();
        assert_eq!(credential_key(a.origin()), credential_key(b.origin()));
        assert_ne!(
            credential_key(a.origin()),
            credential_key("https://example.com:444/")
        );
        assert!(NativeRemote::unauthenticated("http://example.com", None).is_err());
        assert!(NativeRemote::unauthenticated("https://secret@example.com", None).is_err());
    }
}
