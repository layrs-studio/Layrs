//! Durable publication and object transfer.
use super::overlap::overlapped;
use super::*;

/// Objects of one plan.
const UPLOAD_BATCH: usize = 128;

impl NativeRemote {
    pub(crate) fn choose_bound_space(&self, workspace: &NativeWorkspace) -> RemoteResult<SpaceId> {
        let binding = self.binding(workspace)?;
        binding.require_cloned()?;
        Ok(binding.space_id)
    }
    /// Creates the project of `workspace` on the server, in the context given or
    /// in that of `workspace_slug`, under its own Space and base Layer IDs.
    pub fn provision(
        &self,
        workspace: &NativeWorkspace,
        workspace_slug: &str,
        space_slug: &str,
        context_id: Option<&str>,
    ) -> RemoteResult<RemoteProvisionedSpace> {
        if let Some(id) = context_id {
            super::catalog::validate_context_id(id)?;
        }
        self.provision_state(&workspace.state()?, workspace_slug, space_slug, context_id)
    }
    /// Creates on the server the Space that `state` holds, or finds it there.
    pub(super) fn provision_state(
        &self,
        state: &WorkspaceState,
        workspace_slug: &str,
        space_slug: &str,
        context_id: Option<&str>,
    ) -> RemoteResult<RemoteProvisionedSpace> {
        let root = |l: &&Layer| l.kind() == LayerKind::Base && l.parent_layer_ids().is_empty();
        let bases: Vec<_> = state.layers.iter().filter(root).collect();
        let [base] = bases[..] else {
            return Err(NativeRemoteError::Invalid(
                "initial publication requires one base Layer",
            ));
        };
        let response: RemoteProvisionedSpace = self.post(
            "v3/workspaces/provision",
            &serde_json::json!({
                "workspaceSlug": workspace_slug,
                "spaceSlug": space_slug,
                "name": state.space.name(),
                "initialLayer": base,
                "contextId": context_id,
            }),
        )?;
        if response.space_id != *state.space.id() || response.layer_id != *base.id() {
            return Err(NativeRemoteError::Invalid(
                "provisioned identities differ from native identities",
            ));
        }
        Ok(response)
    }
    /// Capture local files, upload the complete immutable closure, then persist a
    /// stable transaction before sending it. A retry replays the exact request.
    pub fn publish(
        &self,
        workspace: &NativeWorkspace,
        mode: LayerMutationMode,
    ) -> RemoteResult<SyncTransactionReceipt> {
        self.publish_state(workspace, Some(mode))
    }
    /// Admit immutable local candidates without moving any remote head or named
    /// reference. Rewritten published heads require a separate authorized Choose.
    /// As with publish, the persisted pending request is retried exactly.
    pub fn publish_candidates(
        &self,
        workspace: &NativeWorkspace,
    ) -> RemoteResult<SyncTransactionReceipt> {
        self.publish_state(workspace, None)
    }
    /// Uploads those of `objects` which the server does not hold yet.
    pub(super) fn upload_missing(
        &self,
        binding: &Binding,
        workspace: &NativeWorkspace,
        graph: &mut GraphObjects,
        objects: &BTreeMap<ObjectDescriptor, StoreObjectId>,
    ) -> RemoteResult<()> {
        let descriptors: Vec<_> = objects.keys().cloned().collect();
        for descriptors in descriptors.chunks(UPLOAD_BATCH) {
            let mut stopped = None;
            loop {
                let plan = self.object_plan(binding, descriptors.to_vec())?;
                let missing = &plan.upload_capabilities;
                match stopped {
                    Some((before, error)) if missing.len() >= before => return Err(error),
                    _ => (),
                }
                graph.hold(
                    workspace,
                    missing.iter().filter_map(|capability| {
                        match &objects[&capability.descriptor] {
                            StoreObjectId::ChunkRaw(id) => Some(id),
                            _ => None,
                        }
                    }),
                )?;
                let sent = overlapped(
                    self.transfer_timeout,
                    missing,
                    |capability| capability.descriptor.encoded_byte_len,
                    |capability| {
                        self.upload(capability, graph.encoded(&objects[&capability.descriptor])?)
                    },
                    Ok,
                );
                match sent {
                    Ok(()) => break,
                    // A slow link outlasts a plan, which then refuses what it
                    // granted (403 when it ends during a request). A new one
                    // grants the rest, as long as each brings some objects in.
                    Err(
                        error @ NativeRemoteError::Service {
                            status: 403 | 404, ..
                        },
                    ) => {
                        stopped = Some((missing.len(), error));
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
    /// Asks which of `objects`, sorted and distinct, the server lacks.
    pub(super) fn object_plan(
        &self,
        binding: &Binding,
        objects: Vec<ObjectDescriptor>,
    ) -> RemoteResult<ObjectPlanResponse> {
        self.transfer_check()?;
        let request = ObjectPlanRequest {
            protocol: SyncV3Protocol::V3,
            message_type: ObjectPlanRequestType::Request,
            space_id: binding.space_id.clone(),
            client_id: binding.client_id.clone(),
            request_id: new_request_id(),
            objects,
        };
        let plan: ObjectPlanResponse = self.post(
            &format!("v3/spaces/{}/object-plans", binding.space_id),
            &request,
        )?;
        plan.validate_v3()
            .map_err(|_| NativeRemoteError::Invalid("invalid object plan"))?;
        if plan.space_id != binding.space_id
            || plan.client_id != binding.client_id
            || plan.request_id != request.request_id
        {
            return Err(NativeRemoteError::Invalid("object plan binding mismatch"));
        }
        // A valid plan is a partition whose missing part has one capability each.
        let planned: BTreeSet<_> = plan
            .present_objects
            .iter()
            .chain(&plan.missing_objects)
            .collect();
        if planned != request.objects.iter().collect() {
            return Err(NativeRemoteError::Invalid(
                "object plan descriptor mismatch",
            ));
        }
        Ok(plan)
    }
    pub(super) fn upload(&self, capability: &UploadCapability, bytes: Vec<u8>) -> RemoteResult<()> {
        self.transfer_check()?;
        let length = bytes.len() as u64;
        let body = match &self.transfer {
            Some(control) => reqwest::blocking::Body::sized(
                super::publication::UploadReader::new(bytes, control.clone()),
                length,
            ),
            None => reqwest::blocking::Body::from(bytes),
        };
        self.transfer_result(
            self.http
                .put(self.transfer_url(&capability.upload_url)?)
                .timeout(self.transfer_timeout)
                .bearer_auth(&capability.token)
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .body(body)
                .send()
                .map_err(NativeRemoteError::from)
                .and_then(checked),
        )?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod tests;
