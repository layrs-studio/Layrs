//! The rows of a batch's entities and Products.
use super::*;

/// A record the Store already holds under an id of `batch` is that very
/// record; the objects in `new` were not held.
pub(super) fn ensure_immutables(
    reader: &dyn ScmReader,
    batch: &WriteBatch,
    new: &HashSet<&StoreObjectId>,
) -> Result<()> {
    for object in batch.canonical_objects() {
        if new.contains(&object.object_id()) {
            continue;
        }
        let differs = match object {
            CanonicalObject::ChunkRaw(v) => reader.get_chunk(v.id())?.is_some_and(|x| x != *v),
            CanonicalObject::FileManifest(v) => {
                reader.get_file_manifest(v.id())?.is_some_and(|x| x != *v)
            }
            CanonicalObject::Tree(v) => reader.get_tree(v.id())?.is_some_and(|x| x != *v),
            CanonicalObject::Symlink(v) => reader.get_symlink(v.id())?.is_some_and(|x| x != *v),
            CanonicalObject::Tombstone(v) => reader.get_tombstone(v.id())?.is_some_and(|x| x != *v),
            CanonicalObject::Step(v) => reader.get_step(v.id())?.is_some_and(|x| x != *v),
            CanonicalObject::RepositoryView(v) => {
                reader.get_repository_view(v.id())?.is_some_and(|x| x != *v)
            }
            CanonicalObject::Conflict(v) => reader.get_conflict(v.id())?.is_some_and(|x| x != *v),
            CanonicalObject::Product(v) => reader.get_product(v.id())?.is_some_and(|x| x != *v),
        };
        if differs {
            return Err(StoreError::Corruption {
                message: format!(
                    "immutable object {} has conflicting payload",
                    object.object_id()
                ),
            });
        }
    }
    for entity in batch.entity_records() {
        let differs = match entity {
            EntityRecord::Space(v) => reader.get_space(v.id())?.is_some_and(|x| x != *v),
            EntityRecord::Layer(v) => reader.get_layer(v.id())?.is_some_and(|x| x != *v),
            EntityRecord::StepObservation(v) => reader
                .get_step_observation(v.id())?
                .is_some_and(|x| x != *v),
            EntityRecord::Operation(v) => reader.get_operation(v.id())?.is_some_and(|x| x != *v),
            EntityRecord::Worktree(v) => reader.get_worktree(v.id())?.is_some_and(|x| x != *v),
            EntityRecord::Marker(v) => reader.get_marker(v.id())?.is_some_and(|x| x != *v),
            EntityRecord::Release(v) => reader.get_release(v.id())?.is_some_and(|x| x != *v),
            EntityRecord::ReleasePublication(v) => reader
                .get_release_publication(v.id())?
                .is_some_and(|x| x != *v),
        };
        if differs {
            return Err(StoreError::Corruption {
                message: format!(
                    "immutable entity {} has conflicting payload",
                    entity.id_str()
                ),
            });
        }
    }
    Ok(())
}

/// The logical id of each Product the batch carries.
pub(super) fn insert_products(connection: &Connection, batch: &WriteBatch) -> Result<()> {
    for object in batch.canonical_objects() {
        if let CanonicalObject::Product(value) = object {
            run(
                connection,
                "INSERT OR IGNORE INTO products(product_object_id,product_id) VALUES(?1,?2)",
                params![value.id().as_str(), value.envelope().logical_id()],
            )?;
        }
    }
    Ok(())
}

pub(super) fn insert_entities(connection: &Connection, batch: &WriteBatch) -> Result<()> {
    // A record after those it references.
    let mut records: Vec<&EntityRecord> = batch.entity_records().iter().collect();
    records.sort_by_key(|record| match record {
        EntityRecord::Space(_) => 0,
        EntityRecord::Layer(_) => 1,
        EntityRecord::Operation(_) => 2,
        EntityRecord::Worktree(_) => 3,
        EntityRecord::Marker(_) => 4,
        EntityRecord::Release(_) => 5,
        EntityRecord::ReleasePublication(_) => 6,
        EntityRecord::StepObservation(_) => 7,
    });
    for record in records {
        insert_entity(connection, record)?;
    }
    Ok(())
}

/// What an Operation or a StepObservation keeps in SQLite (its record is in
/// the batch's pack): its actor and device.
fn insert_identities(
    c: &Connection,
    actor: Option<&ActorId>,
    device: Option<&DeviceId>,
) -> Result<()> {
    for (kind, id) in [
        ("actor", actor.map(|id| id.as_str())),
        ("device", device.map(|id| id.as_str())),
    ] {
        if let Some(id) = id {
            run(
                c,
                "INSERT OR IGNORE INTO history_identities(identity_kind,identity_id) VALUES(?1,?2)",
                params![kind, id],
            )?;
        }
    }
    Ok(())
}

/// The one Initialize Operation of a Space.
fn insert_initializer(c: &Connection, operation: &Operation) -> Result<()> {
    run(
        c,
        "INSERT OR IGNORE INTO space_initializers(space_id,operation_id) VALUES(?1,?2)",
        params![operation.space_id().as_str(), operation.id().as_str()],
    )?;
    let stored: String = c
        .query_row(
            "SELECT operation_id FROM space_initializers WHERE space_id=?1",
            [operation.space_id().as_str()],
            |row| row.get(0),
        )
        .map_err(sql_backend)?;
    if stored != operation.id().as_str() {
        return Err(StoreError::AdmissionRejected {
            kind: "Initialize Operation",
            id: operation.id().to_string(),
        });
    }
    Ok(())
}

fn insert_entity(c: &Connection, e: &EntityRecord) -> Result<()> {
    match e {
        EntityRecord::Space(v) => {
            run(
                c,
                "INSERT OR IGNORE INTO spaces(space_id,payload_json) VALUES(?1,?2)",
                params![v.id().as_str(), json(v)?],
            )?;
        }
        EntityRecord::Layer(v) => {
            run(
                c,
                "INSERT OR IGNORE INTO layers(layer_id,space_id,payload_json) VALUES(?1,?2,?3)",
                params![v.id().as_str(), v.space_id().as_str(), json(v)?],
            )?;
            for (i, p) in v.parent_layer_ids().iter().enumerate() {
                run(
                    c,
                    "INSERT OR IGNORE INTO layer_parents(layer_id,parent_layer_id,ordinal) VALUES(?1,?2,?3)",
                    params![v.id().as_str(), p.as_str(), i],
                )?;
            }
        }
        EntityRecord::Operation(v) => {
            if v.kind() == layrs_core::scm::OperationKind::Initialize {
                insert_initializer(c, v)?;
            }
            insert_identities(c, v.actor_id(), v.device_id())?;
        }
        EntityRecord::Worktree(v) => {
            run(
                c,
                "INSERT OR IGNORE INTO worktrees(worktree_id,space_id,active_operation_id,filesystem_identity,payload_json) VALUES(?1,?2,?3,?4,?5)",
                params![
                    v.id().as_str(),
                    v.space_id().as_str(),
                    v.active_operation_id().as_str(),
                    v.filesystem_identity(),
                    json(v)?
                ],
            )?;
        }
        EntityRecord::Marker(v) => {
            run(
                c,
                "INSERT OR IGNORE INTO markers(marker_id,space_id,target_step_id,payload_json) VALUES(?1,?2,?3,?4)",
                params![
                    v.id().as_str(),
                    v.space_id().as_str(),
                    v.target_step_id().as_str(),
                    json(v)?
                ],
            )?;
            for (i, p) in v.proof_ids().iter().enumerate() {
                run(
                    c,
                    "INSERT OR IGNORE INTO marker_proofs(marker_id,proof_id,ordinal) VALUES(?1,?2,?3)",
                    params![v.id().as_str(), p.as_str(), i],
                )?;
            }
        }
        EntityRecord::Release(v) => {
            run(
                c,
                "INSERT OR IGNORE INTO releases(release_id,space_id,target_step_id,payload_json) VALUES(?1,?2,?3,?4)",
                params![
                    v.id().as_str(),
                    v.space_id().as_str(),
                    v.target_step_id().as_str(),
                    json(v)?
                ],
            )?;
            for (i, p) in v.proof_ids().iter().enumerate() {
                run(
                    c,
                    "INSERT OR IGNORE INTO release_proofs(release_id,proof_id,ordinal) VALUES(?1,?2,?3)",
                    params![v.id().as_str(), p.as_str(), i],
                )?;
            }
        }
        EntityRecord::ReleasePublication(v) => {
            run(
                c,
                "INSERT OR IGNORE INTO release_publications(release_publication_id,release_id,space_id,payload_json) VALUES(?1,?2,?3,?4)",
                params![
                    v.id().as_str(),
                    v.release_id().as_str(),
                    v.space_id().as_str(),
                    json(v)?
                ],
            )?;
        }
        EntityRecord::StepObservation(v) => insert_identities(c, v.actor_id(), v.device_id())?,
    };
    Ok(())
}
