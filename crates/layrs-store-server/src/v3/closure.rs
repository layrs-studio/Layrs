pub(crate) mod conflicts;
pub(crate) mod lineage;
mod renames;
mod walk;
use super::{
    PgV3Repository, V3StoreError, V3StoreResult, load_space_descriptor, load_space_descriptors,
    read_canonical_object, space_steps::SpaceSteps,
};
use futures_util::{StreamExt, stream, stream::BoxStream};
use layrs_core::scm::{
    ConflictId, FileId, FileManifest, ObjectId, SpaceId, StepId, Tombstone, Tree, TreeEntryTarget,
    TreeId,
};
use layrs_sync::v3::{ObjectDescriptor, ObjectKind};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub(crate) const MAX_OBJECT_BYTES: u64 = 64 * 1024 * 1024;
/// Files are verified chunk by chunk (memory is the few read ahead), so file and
/// streamed sizes are unbounded (ADR 0027); only overflow refuses. Chunk
/// references stay bounded, like a manifest object's size.
const MAX_FILE_CHUNKS: usize = 1 << 24;
/// Verification work is charged only beyond `AMPLIFICATION` times the
/// distinct chunk bytes a manifest references: an ordinary file (even a new
/// version reusing stored chunks) costs nothing, while a manifest repeating a
/// few chunks consumes this per-transaction allowance (ADR 0027).
const AMPLIFICATION: u64 = 64;
const MAX_AMPLIFIED_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Objects read ahead of the one being verified, each at most one CAS chunk.
const READ_AHEAD: usize = 4;
/// Descriptors asked for by one statement.
const DESCRIPTORS: usize = 10_000;
/// Edges written by one statement.
const EDGES: usize = 10_000;
/// Files whose manifests are looked up by one statement.
const FILES: usize = 256;

type Descriptors = BTreeMap<String, ObjectDescriptor>;

async fn load_descriptors(
    repo: &PgV3Repository,
    space: &SpaceId,
    ids: BTreeSet<&str>,
) -> V3StoreResult<Descriptors> {
    let ids: Vec<_> = ids.into_iter().collect();
    let mut found = Descriptors::new();
    for ids in ids.chunks(DESCRIPTORS) {
        found.append(&mut load_space_descriptors(repo.pool(), space, ids).await?);
    }
    Ok(found)
}

fn read_ahead<'a>(
    repo: &'a PgV3Repository,
    descriptors: impl Iterator<Item = &'a ObjectDescriptor> + Send + 'a,
) -> BoxStream<'a, V3StoreResult<Vec<u8>>> {
    stream::iter(descriptors)
        .map(|object| read_canonical_object(repo.cas().as_ref(), object, MAX_OBJECT_BYTES))
        .buffered(READ_AHEAD)
        .boxed()
}

/// Reconstructs each manifest from its chunks, incrementally: memory is
/// bounded by the few chunks read ahead. Also returns their descriptors.
pub(crate) async fn verified_manifests(
    repo: &PgV3Repository,
    space: &SpaceId,
    descriptors: &[&ObjectDescriptor],
    verification_bytes: &mut u64,
) -> V3StoreResult<(Vec<V3StoreResult<FileManifest>>, Descriptors)> {
    let mut manifests = Vec::with_capacity(descriptors.len());
    let mut read = read_ahead(repo, descriptors.iter().copied());
    while let Some(bytes) = read.next().await {
        let descriptor = descriptors[manifests.len()];
        manifests.push(bytes.and_then(|bytes| {
            let manifest: FileManifest = serde_json::from_slice(&bytes)
                .map_err(|e| V3StoreError::CorruptObject(e.to_string()))?;
            if manifest.id().as_str() != descriptor.object_id.as_str() {
                return Err(V3StoreError::IdentityMismatch);
            }
            Ok(manifest)
        }));
    }
    for manifest in manifests.iter().flatten() {
        if manifest.chunks().len() > MAX_FILE_CHUNKS {
            return Err(V3StoreError::LimitExceeded {
                resource: "service file chunk references",
                limit: MAX_FILE_CHUNKS as u64,
            });
        }
        // Logical reconstruction work includes repeated chunks and failed manifest
        // candidates. Deduplication cannot turn a tiny CAS into unbounded hashing:
        // work beyond AMPLIFICATION x the distinct bytes referenced is charged.
        let mut distinct = BTreeMap::new();
        for chunk in manifest.chunks() {
            distinct.insert(chunk.chunk_id(), chunk.byte_length());
        }
        let distinct = distinct
            .values()
            .fold(0u64, |total, length| total.saturating_add(*length));
        charge_amplified(
            verification_bytes,
            manifest
                .byte_length()
                .saturating_sub(distinct.saturating_mul(AMPLIFICATION)),
        )?;
    }
    let ids = manifests
        .iter()
        .flatten()
        .flat_map(FileManifest::chunks)
        .map(|chunk| chunk.chunk_id().as_str())
        .collect();
    let chunks = load_descriptors(repo, space, ids).await?;
    for manifest in &mut manifests {
        let known = manifest.as_ref().map_or(Ok(()), |manifest| {
            manifest.chunks().iter().try_for_each(|chunk| {
                let descriptor = chunks
                    .get(chunk.chunk_id().as_str())
                    .ok_or(V3StoreError::NotFound)?;
                if descriptor.kind != ObjectKind::Chunk
                    || descriptor.canonical_byte_len != chunk.byte_length()
                {
                    return Err(V3StoreError::IdentityMismatch);
                }
                Ok(())
            })
        });
        if let Err(error) = known {
            *manifest = Err(error);
        }
    }
    let failures = {
        let content = manifests.iter().flatten().flat_map(FileManifest::chunks);
        let mut content = read_ahead(
            repo,
            content.map(|chunk| &chunks[chunk.chunk_id().as_str()]),
        );
        let mut failures = Vec::new();
        for (index, manifest) in manifests.iter().enumerate() {
            let Ok(manifest) = manifest else { continue };
            let mut verifier = manifest.verifier();
            let mut outcome = Ok(());
            for _ in manifest.chunks() {
                let bytes = content.next().await.expect("one read per chunk");
                outcome = outcome.and_then(|()| {
                    verifier
                        .push(&bytes?)
                        .map_err(|_| V3StoreError::IdentityMismatch)
                });
            }
            let outcome = outcome.and_then(|()| {
                verifier
                    .finish()
                    .map_err(|_| V3StoreError::IdentityMismatch)
            });
            if let Err(error) = outcome {
                failures.push((index, error));
            }
        }
        failures
    };
    for (index, error) in failures {
        manifests[index] = Err(error);
    }
    Ok((manifests, chunks))
}

pub(crate) async fn insert_manifests(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    manifests: &[&FileManifest],
) -> V3StoreResult<()> {
    let (mut ids, mut files, mut lengths) = (vec![], vec![], vec![]);
    let (mut strategies, mut parameters) = (vec![], vec![]);
    let (mut sources, mut ordinals, mut chunks) = (vec![], vec![], vec![]);
    let (mut offsets, mut chunk_lengths) = (vec![], vec![]);
    for manifest in manifests {
        ids.push(manifest.id().as_str());
        files.push(manifest.file_id().as_str());
        lengths.push(super::i64_from_u64(manifest.byte_length())?);
        strategies.push(manifest.chunking().strategy());
        parameters.push(
            serde_jcs::to_string(manifest.chunking())
                .map_err(|e| V3StoreError::Backend(e.to_string()))?,
        );
        for (ordinal, chunk) in manifest.chunks().iter().enumerate() {
            sources.push(manifest.id().as_str());
            ordinals.push(ordinal as i32);
            chunks.push(chunk.chunk_id().as_str());
            offsets.push(super::i64_from_u64(chunk.offset())?);
            chunk_lengths.push(super::i64_from_u64(chunk.byte_length())?);
        }
    }
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query("INSERT INTO file_manifests(file_manifest_id,file_id,file_byte_length,chunker_name,chunker_version,chunker_parameters_jcs,reconstruction_verified_at) SELECT id,file,bytes,name,'1',parameters,transaction_timestamp() FROM UNNEST($1::TEXT[],$2::TEXT[],$3::BIGINT[],$4::TEXT[],$5::TEXT[]) AS m(id,file,bytes,name,parameters) ON CONFLICT(file_manifest_id) DO NOTHING")
        .bind(ids).bind(files).bind(lengths).bind(strategies).bind(parameters).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO file_manifest_chunks(file_manifest_id,ordinal,chunk_id,byte_offset,byte_length) SELECT * FROM UNNEST($1::TEXT[],$2::INTEGER[],$3::TEXT[],$4::BIGINT[],$5::BIGINT[]) ON CONFLICT DO NOTHING")
        .bind(&sources).bind(&ordinals).bind(&chunks).bind(offsets).bind(chunk_lengths).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO canonical_object_edges(source_object_id,ordinal,edge_kind,target_object_id) SELECT source,ordinal,'manifest_chunk',chunk FROM UNNEST($1::TEXT[],$2::INTEGER[],$3::TEXT[]) AS e(source,ordinal,chunk) ON CONFLICT DO NOTHING")
        .bind(&sources).bind(&ordinals).bind(&chunks).execute(&mut **tx).await?;
    Ok(())
}

type ConflictEdgeTargets = Vec<(Option<ObjectId>, Option<FileId>)>;
pub(crate) struct VerifiedClosure {
    pub objects: BTreeMap<ObjectId, ObjectDescriptor>,
    pub trees: BTreeMap<TreeId, Tree>,
    pub conflict_edges: BTreeMap<ConflictId, ConflictEdgeTargets>,
    pub conflict_documents: BTreeMap<ConflictId, layrs_weave::graph_merge::PlannedConflict>,
}

impl VerifiedClosure {
    /// The Conflicts below one of its Trees, and below the terms of these.
    pub fn conflicts_under(&self, root: &TreeId) -> BTreeSet<&ConflictId> {
        let mut conflicts = BTreeSet::new();
        if self.conflict_documents.is_empty() {
            return conflicts;
        }
        let mut seen = BTreeSet::new();
        let mut pending: Vec<_> = self.trees.get(root).into_iter().collect();
        while let Some(tree) = pending.pop() {
            if !seen.insert(tree.id()) {
                continue;
            }
            for entry in tree.entries() {
                let target = entry.target();
                pending.extend(target.tree_id().and_then(|id| self.trees.get(id)));
                let Some(conflict) = target.conflict_id() else {
                    continue;
                };
                if conflicts.insert(conflict) {
                    let terms = self.conflict_edges.get(conflict).into_iter().flatten();
                    let terms = terms.filter_map(|(object, _)| object.as_ref());
                    let trees = terms.filter_map(|id| TreeId::parse(id.as_str()).ok());
                    pending.extend(trees.filter_map(|id| self.trees.get(&id)));
                }
            }
        }
        conflicts
    }
}

pub(crate) async fn verify_tree_closure(
    repo: &PgV3Repository,
    space: &SpaceId,
    roots: Vec<ObjectId>,
    steps: &mut SpaceSteps,
) -> V3StoreResult<VerifiedClosure> {
    let validation_roots = roots
        .iter()
        .map(|id| TreeId::parse(id.as_str()).map_err(|_| V3StoreError::IdentityMismatch))
        .collect::<V3StoreResult<BTreeSet<_>>>()?;
    let mut walk = walk::ClosureWalk::new(repo, space, roots, steps);
    walk.run().await?;
    renames::validate(
        repo,
        space,
        &mut walk.closure,
        walk.steps,
        &validation_roots,
        &mut walk.canonical_bytes,
    )
    .await?;
    Ok(walk.closure)
}

/// The manifests that can reconstruct each file, in a fixed order.
async fn available_manifests(
    repo: &PgV3Repository,
    space: &SpaceId,
    files: &[FileId],
) -> V3StoreResult<Vec<VecDeque<String>>> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        r#"
        SELECT f.ordinal,m.file_manifest_id
        FROM UNNEST($2::TEXT[]) WITH ORDINALITY AS f(file_id,ordinal)
        CROSS JOIN LATERAL (
            SELECT file_manifest_id FROM file_manifests m
            WHERE file_id=f.file_id
              AND (SELECT availability_state FROM space_object_availability
                   WHERE space_id=$1 AND object_id=m.file_manifest_id)='available'
            ORDER BY file_manifest_id LIMIT 129
        ) m
        ORDER BY f.ordinal,m.file_manifest_id
        "#,
    )
    .bind(space.as_str())
    .bind(files.iter().map(FileId::as_str).collect::<Vec<_>>())
    .fetch_all(repo.pool())
    .await?;
    let mut manifests = vec![VecDeque::new(); files.len()];
    for (ordinal, id) in rows {
        manifests[ordinal as usize - 1].push_back(id);
    }
    if manifests.iter().any(|ids| ids.len() > 128) {
        return Err(V3StoreError::LimitExceeded {
            resource: "manifests per File",
            limit: 128,
        });
    }
    Ok(manifests)
}

fn charge_closure(total: &mut u64, bytes: u64) -> V3StoreResult<()> {
    const MAX_CLOSURE: u64 = 256 * 1024 * 1024;
    *total = total
        .checked_add(bytes)
        .ok_or(V3StoreError::LimitExceeded {
            resource: "transaction closure bytes",
            limit: MAX_CLOSURE,
        })?;
    if *total > MAX_CLOSURE {
        return Err(V3StoreError::LimitExceeded {
            resource: "transaction closure bytes",
            limit: MAX_CLOSURE,
        });
    }
    Ok(())
}

fn charge_amplified(total: &mut u64, bytes: u64) -> V3StoreResult<()> {
    let next = total
        .checked_add(bytes)
        .filter(|next| *next <= MAX_AMPLIFIED_BYTES)
        .ok_or(V3StoreError::LimitExceeded {
            resource: "transaction amplified verification bytes",
            limit: MAX_AMPLIFIED_BYTES,
        })?;
    *total = next;
    Ok(())
}

fn charge_stream(total: &mut u64, bytes: u64) -> V3StoreResult<()> {
    let next = total
        .checked_add(bytes)
        .ok_or(V3StoreError::LimitExceeded {
            resource: "transaction streamed content bytes",
            limit: u64::MAX,
        })?;
    *total = next;
    Ok(())
}

pub(crate) async fn insert_tree_edges(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    closure: &VerifiedClosure,
) -> V3StoreResult<()> {
    let trees = closure.trees.values().flat_map(|tree| {
        tree.entries().iter().enumerate().map(|(ordinal, entry)| {
            let (object, file) = match entry.target() {
                TreeEntryTarget::Tree { tree_id } => (Some(tree_id.as_str()), None),
                TreeEntryTarget::Symlink { symlink_id } => (Some(symlink_id.as_str()), None),
                TreeEntryTarget::Tombstone { tombstone_id } => (Some(tombstone_id.as_str()), None),
                TreeEntryTarget::Conflict { conflict_id } => (Some(conflict_id.as_str()), None),
                TreeEntryTarget::File { file_id } => (None, Some(file_id.as_str())),
            };
            let name = Some(entry.name().as_str());
            (
                tree.id().as_str(),
                ordinal as i32,
                "tree_entry",
                object,
                file,
                name,
            )
        })
    });
    let conflicts = closure.conflict_edges.iter().flat_map(|(source, edges)| {
        edges.iter().enumerate().map(|(ordinal, (object, file))| {
            let object = object.as_ref().map(ObjectId::as_str);
            let file = file.as_ref().map(FileId::as_str);
            (
                source.as_str(),
                ordinal as i32,
                "conflict_side",
                object,
                file,
                None,
            )
        })
    });
    let edges: Vec<_> = trees.chain(conflicts).collect();
    for edges in edges.chunks(EDGES) {
        sqlx::query("INSERT INTO canonical_object_edges(source_object_id,ordinal,edge_kind,target_object_id,target_file_id,repo_path) SELECT * FROM UNNEST($1::TEXT[],$2::INTEGER[],$3::TEXT[],$4::TEXT[],$5::TEXT[],$6::TEXT[]) ON CONFLICT DO NOTHING")
            .bind(edges.iter().map(|edge| edge.0).collect::<Vec<_>>())
            .bind(edges.iter().map(|edge| edge.1).collect::<Vec<_>>())
            .bind(edges.iter().map(|edge| edge.2).collect::<Vec<_>>())
            .bind(edges.iter().map(|edge| edge.3).collect::<Vec<_>>())
            .bind(edges.iter().map(|edge| edge.4).collect::<Vec<_>>())
            .bind(edges.iter().map(|edge| edge.5).collect::<Vec<_>>())
            .execute(&mut **tx).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn aggregate_closure_budget_rejects_overflow_and_one_byte_over_limit() {
        let mut total = 0;
        super::charge_closure(&mut total, 256 * 1024 * 1024).unwrap();
        assert!(super::charge_closure(&mut total, 1).is_err());
        let mut total = u64::MAX;
        assert!(super::charge_closure(&mut total, 1).is_err());
    }

    #[test]
    fn amplified_verification_is_bounded_per_transaction() {
        let mut charged = 0;
        super::charge_amplified(&mut charged, super::MAX_AMPLIFIED_BYTES).unwrap();
        assert!(super::charge_amplified(&mut charged, 1).is_err());
        let mut overflow = u64::MAX;
        assert!(super::charge_amplified(&mut overflow, 1).is_err());
        // 100,000 references to one 16 MiB chunk: ~1.5 TiB logical against
        // 1 GiB of amplification-free work, far beyond the allowance.
        let excess = ((100_000u64 * 16) << 20).saturating_sub((16u64 << 20) * super::AMPLIFICATION);
        assert!(super::charge_amplified(&mut 0, excess).is_err());
    }

    #[test]
    fn streamed_budget_does_not_expand_metadata_or_allow_reconstruction_amplification() {
        // Streamed content is unbounded (ADR 0027) but never overflows, and
        // never expands the separately bounded metadata closure.
        let mut streamed = 0;
        for _ in 0..4 {
            super::charge_stream(&mut streamed, 1024 * 1024 * 1024).unwrap();
        }
        assert_eq!(streamed, 4 * 1024 * 1024 * 1024);
        let mut full = u64::MAX;
        assert!(super::charge_stream(&mut full, 1).is_err());
        let mut metadata = 0;
        assert!(super::charge_closure(&mut metadata, 1024 * 1024 * 1024).is_err());
        let mut overflow = u64::MAX;
        assert!(super::charge_stream(&mut overflow, 1).is_err());
        assert_eq!(overflow, u64::MAX);
    }
}
