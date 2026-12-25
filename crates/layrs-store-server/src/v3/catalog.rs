mod chunks;
mod content_acl;
mod reachable;
mod uploads;
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use layrs_core::scm::{FileManifestId, ObjectId, SpaceId};
use layrs_sync::v3::{AuthorizationRoot, Compression, ObjectDescriptor, ObjectKind};
use reachable::{PathClaim, rooted_reachable, rooted_reachable_paths};
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};
pub(super) use uploads::UploadQueue;

use super::{
    AuditPurpose, AuthorizationCheck, AuthorizationTarget, CapabilityActor, ClaimResolution,
    DeniedCode, FetchClaim, FileManifestSelection, PgV3Repository, PreparedCasObject,
    PrincipalContext, RootedFetchAvailability, SpaceObjectAvailability, V3Action, V3StoreError,
    V3StoreResult, require_allowed,
};

#[derive(Debug, Clone)]
pub struct CompleteUploadRequest {
    pub principal: PrincipalContext,
    pub actor: CapabilityActor,
    pub descriptor: ObjectDescriptor,
    pub capability_token: String,
    pub now_unix_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompleteUploadOutcome {
    Admitted,
    AlreadyAdmitted,
}

#[derive(Clone)]
pub struct PgCatalogStore {
    repository: PgV3Repository,
}

impl PgCatalogStore {
    pub fn new(repository: PgV3Repository) -> Self {
        Self { repository }
    }

    pub fn repository(&self) -> &PgV3Repository {
        &self.repository
    }

    /// Catalogues prepared CAS objects and makes them available to `space`,
    /// all or none. The caller owns the SQL transaction.
    pub async fn install(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        space: &SpaceId,
        prepared: &[&PreparedCasObject],
    ) -> V3StoreResult<()> {
        if prepared
            .iter()
            .any(|object| object.store_id.is_empty() || object.storage_key.is_empty())
        {
            return Err(V3StoreError::InvalidDescriptor(
                "CAS catalog binding is incomplete".into(),
            ));
        }
        let descriptors: Vec<_> = prepared.iter().map(|o| o.descriptor.clone()).collect();
        for space in [None, Some(space)] {
            self.repository
                .check_cas_budget(tx, space, &descriptors)
                .await?;
        }
        install_objects(tx, prepared).await?;
        sqlx::query(
            r#"
            INSERT INTO space_object_availability (space_id, object_id, availability_state)
            SELECT $1, UNNEST($2::TEXT[]), 'available'
            ON CONFLICT (space_id, object_id) DO NOTHING
            "#,
        )
        .bind(space.as_str())
        .bind(
            descriptors
                .iter()
                .map(|descriptor| descriptor.object_id.as_str())
                .collect::<Vec<_>>(),
        )
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

#[async_trait]
impl SpaceObjectAvailability for PgCatalogStore {
    async fn is_verified_available(
        &self,
        space_id: &SpaceId,
        descriptor: &ObjectDescriptor,
    ) -> V3StoreResult<bool> {
        let available = self
            .are_verified_available(space_id, std::slice::from_ref(descriptor))
            .await?;
        Ok(available[0])
    }

    async fn are_verified_available(
        &self,
        space_id: &SpaceId,
        descriptors: &[ObjectDescriptor],
    ) -> V3StoreResult<Vec<bool>> {
        let ids: Vec<_> = descriptors.iter().map(|d| d.object_id.as_str()).collect();
        let stored = super::load_space_descriptors(self.repository.pool(), space_id, &ids).await?;
        Ok(descriptors
            .iter()
            .map(|descriptor| stored.get(descriptor.object_id.as_str()) == Some(descriptor))
            .collect())
    }
}

/// Catalogues verified CAS objects, all or none. One already catalogued must
/// carry the same metadata.
async fn install_objects(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    objects: &[&PreparedCasObject],
) -> V3StoreResult<()> {
    let lengths = |length: fn(&ObjectDescriptor) -> u64, of: &[&PreparedCasObject]| {
        of.iter()
            .map(|object| i64_from_u64(length(&object.descriptor)))
            .collect::<V3StoreResult<Vec<_>>>()
    };
    let ids = |of: &[&PreparedCasObject]| -> Vec<String> {
        of.iter()
            .map(|object| object.descriptor.object_id.to_string())
            .collect()
    };
    let mut exact = 0;
    for sql in [
        r#"
        INSERT INTO canonical_objects (
            object_id, store_id, object_kind, canonical_byte_length,
            encoded_byte_length, compression, storage_key,
            verification_state, verified_at
        )
        SELECT *,'verified',transaction_timestamp()
        FROM UNNEST($1::TEXT[],$2::TEXT[],$3::TEXT[],$4::BIGINT[],$5::BIGINT[],$6::TEXT[],$7::TEXT[])
        ON CONFLICT (object_id) DO NOTHING
        "#,
        r#"
        SELECT COUNT(*) FILTER (WHERE (
            SELECT store_id=i.store_id AND object_kind=i.object_kind
               AND canonical_byte_length=i.canonical_len AND encoded_byte_length=i.encoded_len
               AND compression=i.compression AND storage_key=i.storage_key AND verification_state='verified'
            FROM canonical_objects WHERE object_id=i.object_id
        ))
        FROM UNNEST($1::TEXT[],$2::TEXT[],$3::TEXT[],$4::BIGINT[],$5::BIGINT[],$6::TEXT[],$7::TEXT[])
            AS i(object_id,store_id,object_kind,canonical_len,encoded_len,compression,storage_key)
        "#,
    ] {
        exact = sqlx::query_scalar(sql)
            .bind(ids(objects))
            .bind(
                objects
                    .iter()
                    .map(|o| o.store_id.as_str())
                    .collect::<Vec<_>>(),
            )
            .bind(
                objects
                    .iter()
                    .map(|o| object_kind(o.descriptor.kind))
                    .collect::<Vec<_>>(),
            )
            .bind(lengths(|d| d.canonical_byte_len, objects)?)
            .bind(lengths(|d| d.encoded_byte_len, objects)?)
            .bind(
                objects
                    .iter()
                    .map(|o| compression(o.descriptor.compression))
                    .collect::<Vec<_>>(),
            )
            .bind(
                objects
                    .iter()
                    .map(|o| o.storage_key.as_str())
                    .collect::<Vec<_>>(),
            )
            .fetch_optional(&mut **tx)
            .await?
            .unwrap_or(0);
    }
    if exact != objects.len() as i64 {
        return Err(V3StoreError::CorruptObject(
            "ObjectId is already catalogued with different metadata".into(),
        ));
    }
    let chunks: Vec<_> = objects
        .iter()
        .copied()
        .filter(|object| object.descriptor.kind == ObjectKind::Chunk)
        .collect();
    if chunks.is_empty() {
        return Ok(());
    }
    for sql in [
        r#"
        INSERT INTO chunks (chunk_id, raw_byte_length, backend_etag)
        SELECT * FROM UNNEST($1::TEXT[],$2::BIGINT[],$3::TEXT[])
        ON CONFLICT (chunk_id) DO NOTHING
        "#,
        r#"
        SELECT COUNT(*) FILTER (WHERE (
            SELECT raw_byte_length=i.byte_length AND backend_etag IS NOT DISTINCT FROM i.etag
            FROM chunks WHERE chunk_id=i.chunk_id
        ))
        FROM UNNEST($1::TEXT[],$2::BIGINT[],$3::TEXT[]) AS i(chunk_id,byte_length,etag)
        "#,
    ] {
        exact = sqlx::query_scalar(sql)
            .bind(ids(&chunks))
            .bind(lengths(|d| d.canonical_byte_len, &chunks)?)
            .bind(
                chunks
                    .iter()
                    .map(|o| o.backend_etag.as_deref())
                    .collect::<Vec<_>>(),
            )
            .fetch_optional(&mut **tx)
            .await?
            .unwrap_or(0);
    }
    if exact != chunks.len() as i64 {
        return Err(V3StoreError::CorruptObject(
            "Chunk is already catalogued with different metadata".into(),
        ));
    }
    Ok(())
}

#[derive(Clone)]
pub struct PgRootedFetchResolver {
    repository: PgV3Repository,
    principal: PrincipalContext,
    policy_set_id: ObjectId,
    authorization_epoch: u64,
}

impl PgRootedFetchResolver {
    pub fn new(
        repository: PgV3Repository,
        principal: PrincipalContext,
        policy_set_id: ObjectId,
        authorization_epoch: u64,
    ) -> Self {
        Self {
            repository,
            principal,
            policy_set_id,
            authorization_epoch,
        }
    }

    /// Every claim needs the Space first, then its own target. Also tells
    /// whether the Space itself is allowed.
    async fn authorize_claims(
        &self,
        space_id: &SpaceId,
        claims: &[FetchClaim],
    ) -> V3StoreResult<(bool, Vec<bool>)> {
        let authorizer = self.repository.authorizer();
        let space = AuthorizationTarget::Space(space_id.clone());
        let mut check = AuthorizationCheck {
            principal: self.principal.clone(),
            action: V3Action::FetchObject,
            target: space.clone(),
            policy_set_id: self.policy_set_id.clone(),
            authorization_epoch: self.authorization_epoch,
        };
        let mut checks = vec![check.clone()];
        checks.extend(claims.iter().map(|claim| {
            check.at(match claim {
                FetchClaim::Object {
                    repo_path: Some(repo_path),
                    ..
                }
                | FetchClaim::File { repo_path, .. } => AuthorizationTarget::Path {
                    space_id: space_id.clone(),
                    repo_path: repo_path.clone(),
                },
                FetchClaim::Object { object, .. } => AuthorizationTarget::Object {
                    space_id: space_id.clone(),
                    object_id: object.object_id.clone(),
                },
                FetchClaim::AuthorizationSnapshot { .. } => space.clone(),
            })
        }));
        let decisions = authorizer.authorize_all(&checks).await?;
        let general = &decisions[0];
        let mut allowed = Vec::with_capacity(claims.len());
        for (claim, decision) in claims.iter().zip(&decisions[1..]) {
            allowed.push(match claim {
                FetchClaim::AuthorizationSnapshot {
                    authorization_snapshot_id,
                    purpose: AuditPurpose::Audit | AuditPurpose::Administration,
                } => {
                    let check = AuthorizationCheck {
                        action: V3Action::ReadAuditEvidence,
                        target: AuthorizationTarget::Object {
                            space_id: space_id.clone(),
                            object_id: authorization_snapshot_id.clone(),
                        },
                        ..check.clone()
                    };
                    authorizer.authorize(&check).await?.allowed
                }
                _ if !general.allowed => false,
                FetchClaim::File { .. }
                | FetchClaim::Object {
                    repo_path: Some(_), ..
                } if general.content_restricted => {
                    match self.restricted_target(space_id, claim).await? {
                        Some(target) => {
                            check.target = target;
                            authorizer.authorize(&check).await?.allowed
                        }
                        None => false,
                    }
                }
                _ => decision.allowed,
            });
        }
        Ok((general.allowed, allowed))
    }

    async fn resolve_root(
        &self,
        db: &mut sqlx::PgConnection,
        space_id: &SpaceId,
        root: &AuthorizationRoot,
    ) -> V3StoreResult<Option<ObjectId>> {
        let value = match root {
            AuthorizationRoot::Step { step_id } => sqlx::query_scalar::<_, String>(
                "SELECT step_id FROM space_steps WHERE space_id=$1 AND step_id=$2",
            )
            .bind(space_id.as_str())
            .bind(step_id.as_str())
            .fetch_optional(&mut *db)
            .await?,
            AuthorizationRoot::LayerHead {
                layer_id,
                generation,
                head_step_id,
            } => sqlx::query_scalar::<_, String>(
                r#"
                SELECT h.step_id
                FROM spaces s
                JOIN repository_view_layer_heads h
                  ON h.space_id=s.space_id
                 AND h.repository_view_id=s.current_repository_view_id
                WHERE s.space_id=$1 AND s.current_repository_view_generation=$2
                  AND h.layer_id=$3 AND h.step_id=$4
                "#,
            )
            .bind(space_id.as_str())
            .bind(i64_from_u64(*generation)?)
            .bind(layer_id.as_str())
            .bind(head_step_id.as_str())
            .fetch_optional(&mut *db)
            .await?,
            AuthorizationRoot::Product { product } => sqlx::query_scalar::<_, String>(
                "SELECT product_object_id FROM products WHERE space_id=$1 AND product_object_id=$2 AND logical_id=$3",
            )
            .bind(space_id.as_str())
            .bind(product.object_id().as_str())
            .bind(product.logical_id().as_str())
            .fetch_optional(&mut *db)
            .await?,
            AuthorizationRoot::RepositoryView { repository_view_id } => {
                sqlx::query_scalar::<_, String>(
                    "SELECT repository_view_id FROM repository_views WHERE space_id=$1 AND repository_view_id=$2",
                )
                .bind(space_id.as_str())
                .bind(repository_view_id.as_str())
                .fetch_optional(&mut *db)
                .await?
            }
            AuthorizationRoot::PolicySet { policy_set_id } => sqlx::query_scalar::<_, String>(
                "SELECT policy_set_id FROM policy_sets WHERE space_id=$1 AND policy_set_id=$2",
            )
            .bind(space_id.as_str())
            .bind(policy_set_id.as_str())
            .fetch_optional(&mut *db)
            .await?,
        };
        value
            .map(|value| {
                ObjectId::parse(value)
                    .map_err(|_| V3StoreError::CorruptObject("invalid root ObjectId".into()))
            })
            .transpose()
    }

    /// The newest verified reconstruction of each file, or the first preferred
    /// one, whose chunks are all available in this Space.
    async fn select_manifests(
        db: &mut sqlx::PgConnection,
        space_id: &SpaceId,
        files: &[(&str, &[FileManifestId])],
    ) -> V3StoreResult<BTreeMap<usize, FileManifestId>> {
        if files.is_empty() {
            return Ok(BTreeMap::new());
        }
        let file_ids: Vec<_> = files.iter().map(|(file_id, _)| *file_id).collect();
        let preferred: Vec<_> = files
            .iter()
            .map(|(_, ids)| {
                ids.iter()
                    .map(|id| id.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect();
        let rows = sqlx::query(
            r#"
            SELECT f.ordinal, selected.file_manifest_id
            FROM UNNEST($2::TEXT[],$3::TEXT[]) WITH ORDINALITY AS f(file_id,preferred,ordinal)
            CROSS JOIN LATERAL (
                SELECT m.file_manifest_id
                FROM file_manifests m
                WHERE m.file_id=f.file_id
                  AND (SELECT availability_state FROM space_object_availability
                       WHERE space_id=$1 AND object_id=m.file_manifest_id)='available'
                  AND NOT EXISTS (
                      SELECT 1 FROM file_manifest_chunks mc
                      WHERE mc.file_manifest_id=m.file_manifest_id
                        AND (SELECT availability_state FROM space_object_availability
                             WHERE space_id=$1 AND object_id=mc.chunk_id) IS DISTINCT FROM 'available'
                  )
                ORDER BY CASE WHEN f.preferred='' THEN 0
                              ELSE array_position(string_to_array(f.preferred,','), m.file_manifest_id) END NULLS LAST,
                         m.reconstruction_verified_at DESC, m.file_manifest_id COLLATE "C"
                LIMIT 1
            ) selected
            "#,
        )
        .bind(space_id.as_str())
        .bind(file_ids)
        .bind(preferred)
        .fetch_all(db)
        .await?;
        rows.iter()
            .map(|row| {
                let id = FileManifestId::parse(row.get::<String, _>("file_manifest_id"))
                    .map_err(|_| V3StoreError::CorruptObject("invalid FileManifestId".into()))?;
                Ok((row.get::<i64, _>("ordinal") as usize - 1, id))
            })
            .collect()
    }

    /// The Manifest and the Chunks of each File this Space can rebuild.
    pub(super) async fn file_objects(
        repository: &PgV3Repository,
        space_id: &SpaceId,
        files: &[String],
    ) -> V3StoreResult<Vec<(FileManifestId, Vec<ObjectDescriptor>)>> {
        let files: Vec<_> = files.iter().map(|id| (id.as_str(), &[][..])).collect();
        let mut db = repository.pool().acquire().await?;
        let manifests = Self::select_manifests(&mut db, space_id, &files).await?;
        let ids: Vec<_> = manifests.values().map(FileManifestId::as_str).collect();
        let mut chunks = chunks::descriptors(&mut db, space_id, &ids).await?;
        Ok(manifests
            .into_values()
            .map(|id| {
                let chunks = chunks.remove(id.as_str()).unwrap_or_default();
                (id, chunks)
            })
            .collect())
    }

    /// Resolves the claim of one transfer, refused as a whole when the Space
    /// itself is no longer allowed.
    pub async fn resolve_transfer(
        &self,
        space_id: &SpaceId,
        claim: &FetchClaim,
    ) -> V3StoreResult<ClaimResolution> {
        match self
            .resolve_claims(space_id, std::slice::from_ref(claim))
            .await?
        {
            (true, mut resolved) => Ok(resolved.remove(0)),
            (false, _) => Err(V3StoreError::InvalidCapability),
        }
    }

    async fn resolve_claims(
        &self,
        space_id: &SpaceId,
        claims: &[FetchClaim],
    ) -> V3StoreResult<(bool, Vec<ClaimResolution>)> {
        let (space_allowed, allowed) = self.authorize_claims(space_id, claims).await?;
        let mut refused: Vec<_> = allowed
            .into_iter()
            .zip(claims)
            .map(|(allowed, claim)| (!allowed).then(|| denied(claim)))
            .collect();

        let mut db = self.repository.pool().acquire().await?;
        self.refuse_unreachable(&mut db, space_id, claims, &mut refused)
            .await?;

        let (file_indexes, files): (Vec<_>, Vec<_>) = claims
            .iter()
            .enumerate()
            .filter(|(index, _)| refused[*index].is_none())
            .filter_map(|(index, claim)| match claim {
                FetchClaim::File {
                    file_id,
                    preferred_manifest_ids,
                    ..
                } => Some((index, (file_id.as_str(), preferred_manifest_ids.as_slice()))),
                _ => None,
            })
            .unzip();
        let manifests: BTreeMap<_, _> = Self::select_manifests(&mut db, space_id, &files)
            .await?
            .into_iter()
            .map(|(position, manifest)| (file_indexes[position], manifest))
            .collect();
        let manifest_ids: Vec<_> = manifests.values().map(|id| id.as_str()).collect();
        let mut wanted = manifest_ids.clone();
        wanted.extend(claims.iter().filter_map(|claim| match claim {
            FetchClaim::Object { object, .. } => Some(object.object_id.as_str()),
            FetchClaim::AuthorizationSnapshot {
                authorization_snapshot_id,
                ..
            } => Some(authorization_snapshot_id.as_str()),
            FetchClaim::File { .. } => None,
        }));
        let descriptors = super::load_space_descriptors(&mut *db, space_id, &wanted).await?;
        let chunks = chunks::descriptors(&mut db, space_id, &manifest_ids).await?;

        let resolutions = claims
            .iter()
            .enumerate()
            .map(|(index, claim)| match refused[index] {
                Some(code) => Ok(ClaimResolution::Denied(code)),
                None => resolution(claim, manifests.get(&index), &descriptors, &chunks),
            })
            .collect::<V3StoreResult<_>>()?;
        Ok((space_allowed, resolutions))
    }

    /// Refuses the claims not yet refused whose object is not under the root,
    /// or not at the path, that they name.
    async fn refuse_unreachable(
        &self,
        db: &mut sqlx::PgConnection,
        space_id: &SpaceId,
        claims: &[FetchClaim],
        refused: &mut [Option<DeniedCode>],
    ) -> V3StoreResult<()> {
        let mut roots = BTreeMap::new();
        let mut paths = BTreeMap::<ObjectId, Vec<(usize, PathClaim)>>::new();
        let mut anywhere = BTreeMap::<ObjectId, Vec<(usize, &str)>>::new();
        for (index, claim) in claims.iter().enumerate() {
            let (FetchClaim::Object { root, .. } | FetchClaim::File { root, .. }) = claim else {
                continue;
            };
            if refused[index].is_some() {
                continue;
            }
            let key = serde_json::to_vec(root).map_err(|e| V3StoreError::Backend(e.to_string()))?;
            if !roots.contains_key(&key) {
                roots.insert(key.clone(), self.resolve_root(db, space_id, root).await?);
            }
            let Some(root) = &roots[&key] else {
                refused[index] = Some(DeniedCode::InvalidRoot);
                continue;
            };
            let claimed = match claim {
                FetchClaim::Object {
                    object,
                    repo_path: Some(path),
                    ..
                } => PathClaim {
                    target: object.object_id.as_str(),
                    path: path.as_str(),
                    file: false,
                },
                FetchClaim::File {
                    file_id, repo_path, ..
                } => PathClaim {
                    target: file_id.as_str(),
                    path: repo_path.as_str(),
                    file: true,
                },
                FetchClaim::Object { object, .. } => {
                    anywhere
                        .entry(root.clone())
                        .or_default()
                        .push((index, object.object_id.as_str()));
                    continue;
                }
                FetchClaim::AuthorizationSnapshot { .. } => continue,
            };
            paths
                .entry(root.clone())
                .or_default()
                .push((index, claimed));
        }
        for (root, claimed) in anywhere {
            let targets: Vec<_> = claimed.iter().map(|(_, target)| *target).collect();
            let found = rooted_reachable(db, space_id, &root, &targets).await?;
            for (index, target) in claimed {
                if !found.contains(target) {
                    refused[index] = Some(DeniedCode::NotReachable);
                }
            }
        }
        for (root, claimed) in paths {
            let (indexes, claimed): (Vec<_>, Vec<_>) = claimed.into_iter().unzip();
            let found = rooted_reachable_paths(db, space_id, &root, &claimed).await?;
            for (position, index) in indexes.into_iter().enumerate() {
                if !found.contains(&position) {
                    refused[index] = Some(DeniedCode::NotReachable);
                }
            }
        }
        Ok(())
    }
}

/// What a claim that is not refused gives: the objects of its file through
/// `manifest`, or the object it names.
fn resolution(
    claim: &FetchClaim,
    manifest: Option<&FileManifestId>,
    descriptors: &BTreeMap<String, ObjectDescriptor>,
    chunks: &BTreeMap<String, Vec<ObjectDescriptor>>,
) -> V3StoreResult<ClaimResolution> {
    let (object_id, kind) = match claim {
        FetchClaim::Object { object, .. } => (&object.object_id, object.kind),
        FetchClaim::AuthorizationSnapshot {
            authorization_snapshot_id,
            ..
        } => (authorization_snapshot_id, ObjectKind::AuthorizationSnapshot),
        FetchClaim::File { file_id, .. } => {
            let Some(manifest) = manifest else {
                return Ok(ClaimResolution::Denied(DeniedCode::NoVerifiedManifest));
            };
            let manifest_descriptor = descriptors
                .get(manifest.as_str())
                .cloned()
                .ok_or_else(|| V3StoreError::CorruptObject("missing manifest".into()))?;
            let chunk_descriptors = chunks.get(manifest.as_str()).cloned().unwrap_or_default();
            let mut descriptors = vec![manifest_descriptor.clone()];
            descriptors.extend(chunk_descriptors.iter().cloned());
            return Ok(ClaimResolution::Available {
                descriptors,
                file_manifest_selection: Some(FileManifestSelection {
                    file_id: file_id.clone(),
                    file_manifest_id: manifest.clone(),
                    manifest_descriptor,
                    chunk_descriptors,
                }),
            });
        }
    };
    Ok(match descriptors.get(object_id.as_str()) {
        Some(descriptor) if descriptor.kind == kind => ClaimResolution::Available {
            descriptors: vec![descriptor.clone()],
            file_manifest_selection: None,
        },
        _ => ClaimResolution::Denied(DeniedCode::NotAvailable),
    })
}

fn denied(claim: &FetchClaim) -> DeniedCode {
    match claim {
        FetchClaim::AuthorizationSnapshot { .. } => DeniedCode::AuditDenied,
        FetchClaim::Object {
            repo_path: Some(_), ..
        }
        | FetchClaim::File { .. } => DeniedCode::PathDenied,
        _ => DeniedCode::NotReachable,
    }
}

#[async_trait]
impl RootedFetchAvailability for PgRootedFetchResolver {
    async fn resolve(
        &self,
        space_id: &SpaceId,
        claim: &FetchClaim,
    ) -> V3StoreResult<ClaimResolution> {
        let mut resolved = self
            .resolve_all(space_id, std::slice::from_ref(claim))
            .await?;
        Ok(resolved.remove(0))
    }

    async fn resolve_all(
        &self,
        space_id: &SpaceId,
        claims: &[FetchClaim],
    ) -> V3StoreResult<Vec<ClaimResolution>> {
        Ok(self.resolve_claims(space_id, claims).await?.1)
    }
}

pub(crate) fn object_kind(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Step => "step",
        ObjectKind::RepositoryView => "repository_view",
        ObjectKind::Chunk => "chunk",
        ObjectKind::FileManifest => "file_manifest",
        ObjectKind::Tree => "tree",
        ObjectKind::Conflict => "conflict",
        ObjectKind::Symlink => "symlink",
        ObjectKind::Tombstone => "tombstone",
        ObjectKind::Evidence => "evidence",
        ObjectKind::Product => "product",
        ObjectKind::PolicySet => "policy_set",
        ObjectKind::AuthorizationSnapshot => "authorization_snapshot",
    }
}

pub(crate) fn compression(value: Compression) -> &'static str {
    match value {
        Compression::Identity => "identity",
        Compression::Zstd => "zstd",
    }
}

pub(crate) fn i64_from_u64(value: u64) -> V3StoreResult<i64> {
    i64::try_from(value).map_err(|_| V3StoreError::InvalidCapability)
}

fn token_digest(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

fn verify_stored_descriptor(
    row: &sqlx::postgres::PgRow,
    descriptor: &ObjectDescriptor,
) -> V3StoreResult<()> {
    let canonical = i64_from_u64(descriptor.canonical_byte_len)?;
    let encoded = i64_from_u64(descriptor.encoded_byte_len)?;
    if row.get::<String, _>("object_kind") != object_kind(descriptor.kind)
        || row.get::<i64, _>("canonical_byte_length") != canonical
        || row.get::<i64, _>("encoded_byte_length") != encoded
        || row.get::<String, _>("compression") != compression(descriptor.compression)
    {
        return Err(V3StoreError::InvalidCapability);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_digests_do_not_store_bearer_secret() {
        let digest = token_digest("bearer-secret");
        assert_ne!(digest, "bearer-secret");
        assert_eq!(digest, token_digest("bearer-secret"));
    }
}
