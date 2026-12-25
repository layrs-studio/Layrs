use async_trait::async_trait;
use layrs_core::scm::StoreId;
use layrs_sync::v3::ObjectDescriptor;

use super::{
    ByteRange, CasByteStream, CatalogedCas, FsServerCas, PreparedCasObject, PutOutcome, ServerCas,
    V3StoreError, V3StoreResult, fs_cas::storage_key,
};

#[derive(Clone)]
pub struct CatalogedFsCas {
    store_id: StoreId,
    inner: FsServerCas,
}

impl CatalogedFsCas {
    pub fn new(store_id: StoreId, inner: FsServerCas) -> Self {
        Self { store_id, inner }
    }
}

#[async_trait]
impl ServerCas for CatalogedFsCas {
    async fn put_if_absent(
        &self,
        descriptor: &ObjectDescriptor,
        body: CasByteStream,
    ) -> V3StoreResult<PutOutcome> {
        self.inner.put_if_absent(descriptor, body).await
    }

    async fn holds(&self, descriptor: &ObjectDescriptor) -> V3StoreResult<bool> {
        self.inner.holds(descriptor).await
    }

    async fn verified_stream(&self, descriptor: &ObjectDescriptor) -> V3StoreResult<CasByteStream> {
        self.inner.verified_stream(descriptor).await
    }

    async fn verified_range(
        &self,
        descriptor: &ObjectDescriptor,
        range: ByteRange,
    ) -> V3StoreResult<CasByteStream> {
        self.inner.verified_range(descriptor, range).await
    }
}

#[async_trait]
impl CatalogedCas for CatalogedFsCas {
    async fn verify_existing(
        &self,
        descriptor: &ObjectDescriptor,
    ) -> V3StoreResult<PreparedCasObject> {
        if !self.inner.holds(descriptor).await? {
            return Err(V3StoreError::NotFound);
        }
        Ok(PreparedCasObject {
            descriptor: descriptor.clone(),
            store_id: self.store_id.to_string(),
            storage_key: storage_key(descriptor),
        })
    }
}
