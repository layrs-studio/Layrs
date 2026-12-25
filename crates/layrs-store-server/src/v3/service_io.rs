//! Shared bounded reads for the native service and policy evaluator.
use super::{CatalogedCas, PrincipalContext, V3StoreError, V3StoreResult};
use futures_util::StreamExt;
use layrs_core::scm::{ActorId, ObjectId, SpaceId};
use layrs_sync::v3::{Compression, ObjectDescriptor, PrincipalId};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use std::{collections::BTreeMap, io::Read};

pub async fn load_principal_context(
    db: impl sqlx::PgExecutor<'_>,
    id: &PrincipalId,
) -> V3StoreResult<PrincipalContext> {
    let row = sqlx::query("SELECT actor_id, deployment_id, subject_digest FROM principals WHERE principal_id=$1 AND status='active'")
        .bind(id.as_str()).fetch_optional(db).await?.ok_or(V3StoreError::InvalidCapability)?;
    PrincipalContext::new(
        id.clone(),
        ActorId::parse(row.get::<String, _>("actor_id"))
            .map_err(|_| V3StoreError::InvalidCapability)?,
        row.get::<String, _>("deployment_id"),
        row.get::<String, _>("subject_digest"),
    )
}

pub async fn load_space_descriptor(
    db: impl sqlx::PgExecutor<'_>,
    space: &SpaceId,
    id: &ObjectId,
) -> V3StoreResult<ObjectDescriptor> {
    load_space_descriptors(db, space, &[id.as_str()])
        .await?
        .remove(id.as_str())
        .ok_or(V3StoreError::NotFound)
}

/// Verified objects available in this Space among the `wanted` ids, each looked
/// up by key.
macro_rules! available {
    ($wanted:literal) => {
        concat!(
            "SELECT o.* FROM (",
            $wanted,
            ") AS wanted(id) CROSS JOIN LATERAL (
                SELECT object_id, object_kind, canonical_byte_length, encoded_byte_length, compression
                FROM canonical_objects WHERE object_id=wanted.id AND verification_state='verified'
                  AND (SELECT availability_state FROM space_object_availability
                       WHERE space_id=$1 AND object_id=wanted.id)='available'
                LIMIT 1
            ) o"
        )
    };
}

fn by_id(rows: Vec<PgRow>) -> V3StoreResult<BTreeMap<String, ObjectDescriptor>> {
    rows.iter()
        .map(|row| {
            Ok((
                row.get("object_id"),
                super::plan_store::descriptor_from_row(row)?,
            ))
        })
        .collect()
}

/// Verified objects available in this Space, by ObjectId; others are absent.
pub(crate) async fn load_space_descriptors(
    db: impl sqlx::PgExecutor<'_>,
    space: &SpaceId,
    ids: &[&str],
) -> V3StoreResult<BTreeMap<String, ObjectDescriptor>> {
    by_id(
        sqlx::query(available!("SELECT UNNEST($2::TEXT[])"))
            .bind(space.as_str())
            .bind(ids)
            .fetch_all(db)
            .await?,
    )
}

/// The same for a PolicySet, its Policies and all they depend on.
pub(crate) async fn load_policy_descriptors(
    db: impl sqlx::PgExecutor<'_>,
    space: &SpaceId,
    policy_set_id: &ObjectId,
) -> V3StoreResult<BTreeMap<String, ObjectDescriptor>> {
    by_id(
        sqlx::query(available!(
            "SELECT $2::TEXT
             UNION SELECT policy_product_object_id FROM policy_set_entries WHERE policy_set_id=$2
             UNION SELECT jsonb_array_elements_text(dependency_object_ids_jcs::JSONB)
             FROM policy_set_entries WHERE policy_set_id=$2"
        ))
        .bind(space.as_str())
        .bind(policy_set_id.as_str())
        .fetch_all(db)
        .await?,
    )
}

/// Holds distinct objects verified and available until the transaction ends;
/// false if one of them is not.
pub(crate) async fn lock_available<'a>(
    tx: &mut Transaction<'_, Postgres>,
    space: &SpaceId,
    objects: impl IntoIterator<Item = &'a ObjectId>,
) -> V3StoreResult<bool> {
    let objects: Vec<_> = objects.into_iter().map(ObjectId::as_str).collect();
    let locked = sqlx::query("SELECT a.object_id FROM space_object_availability a JOIN canonical_objects o ON o.object_id=a.object_id WHERE a.space_id=$1 AND a.object_id=ANY($2) AND a.availability_state='available' AND o.verification_state='verified' ORDER BY a.object_id FOR SHARE OF a,o")
        .bind(space.as_str()).bind(&objects).fetch_all(&mut **tx).await?;
    Ok(locked.len() == objects.len())
}

/// Collects only explicitly bounded metadata/content. Large transfers use CAS streams.
pub async fn read_canonical_object(
    cas: &dyn CatalogedCas,
    descriptor: &ObjectDescriptor,
    limit: u64,
) -> V3StoreResult<Vec<u8>> {
    if descriptor.canonical_byte_len > limit || descriptor.encoded_byte_len > limit {
        return Err(V3StoreError::LimitExceeded {
            resource: "service object",
            limit,
        });
    }
    let mut stream = cas.verified_stream(descriptor).await?;
    let mut encoded = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if (encoded.len() as u64).saturating_add(chunk.len() as u64) > descriptor.encoded_byte_len {
            return Err(V3StoreError::CorruptObject(
                "encoded length overflow".into(),
            ));
        }
        encoded.extend_from_slice(&chunk);
    }
    if encoded.len() as u64 != descriptor.encoded_byte_len {
        return Err(V3StoreError::CorruptObject(
            "incomplete encoded object".into(),
        ));
    }
    let bytes = match descriptor.compression {
        Compression::Identity => encoded,
        Compression::Zstd => {
            let mut result = Vec::new();
            zstd::stream::read::Decoder::new(encoded.as_slice())?
                .take(limit.saturating_add(1))
                .read_to_end(&mut result)?;
            result
        }
    };
    if bytes.len() as u64 != descriptor.canonical_byte_len {
        return Err(V3StoreError::CorruptObject(
            "canonical length mismatch".into(),
        ));
    }
    Ok(bytes)
}
