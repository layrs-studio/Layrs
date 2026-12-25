use super::*;

struct Finish(NativeTransferControl);
impl Drop for Finish {
    fn drop(&mut self) {
        self.0.finish();
    }
}
impl NativeRemote {
    /// No implicit Capture. Cancellation only confirms that no transaction was
    /// journaled/sent by this attempt; immutable uploaded objects may remain.
    pub fn publish_cancellable(
        &self,
        workspace: &NativeWorkspace,
        mode: LayerMutationMode,
        control: &NativeTransferControl,
    ) -> RemoteResult<SyncTransactionReceipt> {
        let _finish = Finish(control.clone());
        self.controlled(control).publish(workspace, mode)
    }
    pub fn publish_candidates_cancellable(
        &self,
        workspace: &NativeWorkspace,
        control: &NativeTransferControl,
    ) -> RemoteResult<SyncTransactionReceipt> {
        let _finish = Finish(control.clone());
        self.controlled(control).publish_candidates(workspace)
    }
    fn controlled(&self, control: &NativeTransferControl) -> Self {
        Self {
            http: self.http.clone(),
            origin: self.origin.clone(),
            token: self.token.clone(),
            transfer: Some(control.clone()),
            transfer_timeout: Duration::from_secs(30),
            download_cache: self.download_cache.clone(),
        }
    }
    pub fn clone_into_cancellable(
        &self,
        root: impl AsRef<Path>,
        space: &SpaceId,
        name: &str,
        control: &NativeTransferControl,
    ) -> RemoteResult<NativeWorkspace> {
        let _finish = Finish(control.clone());
        self.controlled(control).clone_into(root, space, name)
    }
    pub fn receive_cancellable(
        &self,
        workspace: &NativeWorkspace,
        control: &NativeTransferControl,
    ) -> RemoteResult<ReceiveReport> {
        let _finish = Finish(control.clone());
        self.controlled(control).receive(workspace)
    }
    pub(super) fn transfer_check(&self) -> RemoteResult<()> {
        if let Some(control) = &self.transfer {
            control.check()?;
        }
        Ok(())
    }
    pub(super) fn transfer_begin_commit(&self) -> RemoteResult<()> {
        if let Some(control) = &self.transfer {
            control.begin_commit()?;
        }
        Ok(())
    }
    pub(super) fn transfer_result<T>(&self, result: RemoteResult<T>) -> RemoteResult<T> {
        self.transfer_check()?;
        result
    }
}
