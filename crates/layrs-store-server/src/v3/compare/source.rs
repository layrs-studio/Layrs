//! Comparison's I/O boundary; admission and authorization remain live checks.
use super::*;
use async_trait::async_trait;
use layrs_sync::v3::ObjectDescriptor;
use std::sync::{Mutex, MutexGuard, PoisonError};

#[async_trait]
pub(super) trait Source: Sync {
    async fn allowed(&self, target: AuthorizationTarget) -> V3StoreResult<()>;
    /// The check of every target; the first refusal ends the comparison.
    async fn all_allowed(&self, targets: Vec<AuthorizationTarget>) -> V3StoreResult<()> {
        for target in targets {
            self.allowed(target).await?;
        }
        Ok(())
    }
    /// Looks up together the files one Tree occurrence is about to read.
    async fn expect(&self, _files: &[&FileId]) -> V3StoreResult<()> {
        Ok(())
    }
    async fn admitted(&self, id: &StepId) -> V3StoreResult<()>;
    async fn manifest(&self, id: &FileId) -> V3StoreResult<String>;
    async fn descriptor(&self, id: &ObjectId) -> V3StoreResult<ObjectDescriptor>;
    async fn read(&self, descriptor: &ObjectDescriptor) -> V3StoreResult<Vec<u8>>;
}

pub(super) struct PgSource<'a> {
    repo: &'a PgV3Repository,
    check: AuthorizationCheck,
    expected: Mutex<Expected>,
}
/// What the catalog says of the files of the Tree being read, and of nothing
/// else: another occurrence is looked up again.
#[derive(Default)]
struct Expected {
    manifests: BTreeMap<String, String>,
    descriptors: BTreeMap<String, ObjectDescriptor>,
}
impl<'a> PgSource<'a> {
    pub fn new(
        repo: &'a PgV3Repository,
        principal: &PrincipalContext,
        authority: &SpaceAuthority,
    ) -> Self {
        Self {
            repo,
            check: authority.check(principal, V3Action::FetchObject),
            expected: Mutex::default(),
        }
    }
    fn space(&self) -> &SpaceId {
        self.check.target.space_id()
    }
    fn expected(&self) -> MutexGuard<'_, Expected> {
        self.expected.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl Source for PgSource<'_> {
    async fn allowed(&self, target: AuthorizationTarget) -> V3StoreResult<()> {
        self.all_allowed(vec![target]).await
    }

    async fn all_allowed(&self, targets: Vec<AuthorizationTarget>) -> V3StoreResult<()> {
        let checks: Vec<_> = targets.into_iter().map(|t| self.check.at(t)).collect();
        let decisions = self.repo.authorizer().authorize_all(&checks).await?;
        decisions.into_iter().try_for_each(require_allowed)
    }

    async fn expect(&self, files: &[&FileId]) -> V3StoreResult<()> {
        let files: Vec<_> = files.iter().map(|id| id.as_str()).collect();
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT f.id,m.file_manifest_id FROM (SELECT DISTINCT UNNEST($2::TEXT[])) AS f(id)
             CROSS JOIN LATERAL (
                 SELECT file_manifest_id FROM file_manifests
                 WHERE file_id=f.id AND reconstruction_verified_at IS NOT NULL
                   AND (SELECT availability_state FROM space_object_availability
                        WHERE space_id=$1 AND object_id=file_manifest_id)='available'
                 ORDER BY file_manifest_id LIMIT 1
             ) m",
        )
        .bind(self.space().as_str())
        .bind(files)
        .fetch_all(self.repo.pool())
        .await?;
        let mut objects: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT c.chunk_id FROM UNNEST($1::TEXT[]) AS m(id) CROSS JOIN LATERAL (
                 SELECT chunk_id FROM file_manifest_chunks WHERE file_manifest_id=m.id
                 ORDER BY ordinal LIMIT 64
             ) c LIMIT 10000",
        )
        .bind(rows.iter().map(|(_, id)| id.as_str()).collect::<Vec<_>>())
        .fetch_all(self.repo.pool())
        .await?;
        objects.extend(rows.iter().map(|(_, id)| id.clone()));
        let objects: Vec<_> = objects.iter().map(String::as_str).collect();
        let descriptors = load_space_descriptors(self.repo.pool(), self.space(), &objects).await?;
        *self.expected() = Expected {
            manifests: rows.into_iter().collect(),
            descriptors,
        };
        Ok(())
    }

    async fn admitted(&self, id: &StepId) -> V3StoreResult<()> {
        let admitted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM space_steps WHERE space_id=$1 AND step_id=$2)",
        )
        .bind(self.space().as_str())
        .bind(id.as_str())
        .fetch_one(self.repo.pool())
        .await?;
        if admitted {
            Ok(())
        } else {
            Err(V3StoreError::NotFound)
        }
    }

    async fn manifest(&self, id: &FileId) -> V3StoreResult<String> {
        if let Some(manifest) = self.expected().manifests.get(id.as_str()) {
            return Ok(manifest.clone());
        }
        sqlx::query_scalar("SELECT m.file_manifest_id FROM file_manifests m JOIN space_object_availability a ON a.object_id=m.file_manifest_id WHERE a.space_id=$1 AND m.file_id=$2 AND a.availability_state='available' AND m.reconstruction_verified_at IS NOT NULL ORDER BY m.file_manifest_id LIMIT 1")
            .bind(self.space().as_str()).bind(id.as_str())
            .fetch_optional(self.repo.pool()).await?
            .ok_or(V3StoreError::NotFound)
    }

    async fn descriptor(&self, id: &ObjectId) -> V3StoreResult<ObjectDescriptor> {
        if let Some(descriptor) = self.expected().descriptors.get(id.as_str()) {
            return Ok(descriptor.clone());
        }
        load_space_descriptor(self.repo.pool(), self.space(), id).await
    }

    async fn read(&self, descriptor: &ObjectDescriptor) -> V3StoreResult<Vec<u8>> {
        read_canonical_object(self.repo.cas().as_ref(), descriptor, MAX_FILE).await
    }
}
