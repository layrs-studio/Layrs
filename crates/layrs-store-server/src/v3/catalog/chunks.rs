//! One bounded metadata query for all manifests, including repeated chunk occurrences.
use super::*;
use std::collections::BTreeMap;

pub(super) async fn descriptors(
    db: &mut sqlx::PgConnection,
    space: &SpaceId,
    manifests: &[&str],
) -> V3StoreResult<BTreeMap<String, Vec<ObjectDescriptor>>> {
    if manifests.is_empty() {
        return Ok(BTreeMap::new());
    }
    // The canonical manifest retains occurrence order and offsets. Capabilities
    // describe unique immutable objects, never one copy per occurrence.
    let rows = sqlx::query(
        r#"
        SELECT c.file_manifest_id,c.chunk_id AS object_id,o.object_kind,o.canonical_byte_length,
            o.encoded_byte_length,o.compression,o.verification_state,
            (SELECT availability_state FROM space_object_availability WHERE space_id=$1 AND object_id=c.chunk_id) AS availability_state
        FROM (
            SELECT DISTINCT file_manifest_id,chunk_id FROM file_manifest_chunks WHERE file_manifest_id=ANY($2)
        ) c LEFT JOIN LATERAL (
            SELECT * FROM canonical_objects WHERE object_id=c.chunk_id LIMIT 1
        ) o ON TRUE ORDER BY object_id LIMIT 100001
    "#,
    )
    .bind(space.as_str())
    .bind(manifests)
    .fetch_all(&mut *db)
    .await?;
    if rows.len() > 100_000 {
        return Err(V3StoreError::LimitExceeded {
            resource: "manifest chunk descriptors",
            limit: 100_000,
        });
    }
    let mut chunks = BTreeMap::<String, Vec<_>>::new();
    for row in &rows {
        if row
            .get::<Option<String>, _>("availability_state")
            .as_deref()
            != Some("available")
            || row
                .get::<Option<String>, _>("verification_state")
                .as_deref()
                != Some("verified")
            || row.get::<Option<String>, _>("object_kind").as_deref() != Some("chunk")
        {
            return Err(V3StoreError::CorruptObject(
                "missing verified Space Chunk".into(),
            ));
        }
        chunks
            .entry(row.get("file_manifest_id"))
            .or_default()
            .push(super::super::plan_store::descriptor_from_row(row)?);
    }
    Ok(chunks)
}
