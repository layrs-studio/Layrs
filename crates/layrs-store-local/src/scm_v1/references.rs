//! Every reference between the records and rows of a Store, typed and listed
//! once: the writer checks a batch's (`check_batch`), fsck the whole Store's.
//! Records live in packs, so no foreign key can hold them.
use layrs_core::scm::{FileId, OperationId, StepId};
use layrs_store::scm::{
    CanonicalConflict, CanonicalObject, EntityRecord, Result, StoreError, StoreMutation,
    StoreObjectId, WriteBatch,
};
use layrs_weave::graph_merge::{ConflictReferences, PlannedConflict};
use rusqlite::{Connection, OptionalExtension};

/// What a record names, which must exist.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Reference {
    /// A canonical record of this kind, admitted or not.
    Record(StoreObjectId),
    /// A File: some manifest of it. Those of a Tree are not listed: admission
    /// closes them, and fsck counts them.
    File(FileId),
    /// A Step a Conflict comes from. It may be missing: a clone brings those
    /// that its heads reach.
    Origin(StepId),
    /// A metadata row: (table, key column, key).
    Row(&'static str, &'static str, String),
    /// A history record (Operation), by its id.
    History(u8, String),
}

impl Reference {
    fn row(table: &'static str, column: &'static str, id: impl ToString) -> Self {
        Self::Row(table, column, id.to_string())
    }

    fn operation(id: &OperationId) -> Self {
        Self::History(super::cas::OPERATION_KIND, id.as_str().to_owned())
    }
}

/// What `conflict` names, or why it is not one.
pub(crate) fn conflict_references(conflict: &CanonicalConflict) -> Result<ConflictReferences> {
    PlannedConflict::from_canonical_bytes(conflict.canonical_json())
        .and_then(|parsed| parsed.references())
        .map_err(|error| StoreError::Corruption {
            message: format!("Conflict {}: {error}", conflict.id()),
        })
}

pub(crate) fn object_references(object: &CanonicalObject) -> Result<Vec<Reference>> {
    let mut references = Vec::new();
    match object {
        CanonicalObject::Tree(tree) => {
            for entry in tree.entries() {
                let target = entry.target();
                if let Some(id) = target.tree_id() {
                    references.push(Reference::Record(StoreObjectId::Tree(id.clone())));
                }
                if let Some(id) = target.conflict_id() {
                    references.push(Reference::Record(StoreObjectId::Conflict(id.clone())));
                }
                if let Some(id) = target.symlink_id() {
                    references.push(Reference::Record(StoreObjectId::Symlink(id.clone())));
                }
                if let Some(id) = target.tombstone_id() {
                    references.push(Reference::Record(StoreObjectId::Tombstone(id.clone())));
                }
            }
        }
        CanonicalObject::Step(step) => {
            references.push(Reference::Record(StoreObjectId::Tree(
                step.root_tree_id().clone(),
            )));
            references.extend(
                step.parent_step_ids()
                    .iter()
                    .map(|parent| Reference::Record(StoreObjectId::Step(parent.clone()))),
            );
        }
        CanonicalObject::RepositoryView(view) => {
            references.push(Reference::row("spaces", "space_id", view.space_id()));
            for heads in view.layer_heads() {
                references.push(Reference::row("layers", "layer_id", heads.layer_id()));
                references.extend(
                    heads
                        .step_ids()
                        .iter()
                        .map(|step| Reference::Record(StoreObjectId::Step(step.clone()))),
                );
            }
            references.extend(
                view.marker_ids()
                    .iter()
                    .map(|marker| Reference::row("markers", "marker_id", marker)),
            );
            references.extend(
                view.release_ids()
                    .iter()
                    .map(|release| Reference::row("releases", "release_id", release)),
            );
            for state in view.worktrees() {
                references.push(Reference::row(
                    "worktrees",
                    "worktree_id",
                    state.worktree_id(),
                ));
                if let Some(layer) = state.active_layer_id() {
                    references.push(Reference::row("layers", "layer_id", layer));
                }
                if let Some(step) = state.base_step_id() {
                    references.push(Reference::Record(StoreObjectId::Step(step.clone())));
                }
                if let Some(tree) = state.materialized_tree_id() {
                    references.push(Reference::Record(StoreObjectId::Tree(tree.clone())));
                }
            }
        }
        CanonicalObject::Product(product) => {
            references.extend(
                product
                    .direct_dependencies()
                    .into_iter()
                    .map(Reference::Record),
            );
        }
        CanonicalObject::Conflict(conflict) => {
            let names = conflict_references(conflict)?;
            references.extend(names.origins.into_iter().map(Reference::Origin));
            references.extend(names.files.into_iter().map(Reference::File));
            let trees = names.trees.into_iter().map(StoreObjectId::Tree);
            let symlinks = names.symlinks.into_iter().map(StoreObjectId::Symlink);
            references.extend(trees.chain(symlinks).map(Reference::Record));
        }
        CanonicalObject::ChunkRaw(_)
        | CanonicalObject::FileManifest(_)
        | CanonicalObject::Symlink(_)
        | CanonicalObject::Tombstone(_) => {}
    }
    Ok(references)
}

pub(crate) fn entity_references(record: &EntityRecord) -> Vec<Reference> {
    let step = |id: &StepId| Reference::Record(StoreObjectId::Step(id.clone()));
    match record {
        EntityRecord::Operation(value) => {
            let mut references = vec![
                Reference::row("spaces", "space_id", value.space_id()),
                Reference::Record(StoreObjectId::RepositoryView(
                    value.resulting_view_id().clone(),
                )),
            ];
            references.extend(
                value
                    .parent_operation_ids()
                    .iter()
                    .map(Reference::operation),
            );
            for rewrite in value.rewrite_map() {
                references.push(step(rewrite.old_step_id()));
                references.extend(rewrite.new_step_ids().iter().map(step));
            }
            references
        }
        EntityRecord::StepObservation(value) => {
            let mut references = vec![step(value.step_id())];
            if let Some(space) = value.space_id() {
                references.push(Reference::row("spaces", "space_id", space));
            }
            if let Some(worktree) = value.worktree_id() {
                references.push(Reference::row("worktrees", "worktree_id", worktree));
            }
            references.extend(value.operation_id().map(Reference::operation));
            references
        }
        EntityRecord::Worktree(value) => vec![Reference::operation(value.active_operation_id())],
        EntityRecord::ReleasePublication(value) => value
            .operation_id()
            .map(Reference::operation)
            .into_iter()
            .collect(),
        EntityRecord::Marker(value) => vec![step(value.target_step_id())],
        EntityRecord::Release(value) => vec![step(value.target_step_id())],
        _ => Vec::new(),
    }
}

/// Whether metadata row `reference` exists.
pub(crate) fn row_exists(
    connection: &Connection,
    table: &'static str,
    column: &'static str,
    id: &str,
) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(&format!("SELECT 1 FROM {table} WHERE {column}=?1"))?
        .query_row([id], |_| Ok(()))
        .optional()
        .map(|found| found.is_some())
}

/// What `reference` names, for a message.
pub(crate) fn label(reference: &Reference) -> &'static str {
    match reference {
        Reference::Record(id) => match id {
            StoreObjectId::ChunkRaw(_) => "Chunk",
            StoreObjectId::FileManifest(_) => "FileManifest",
            StoreObjectId::Tree(_) => "Tree",
            StoreObjectId::Symlink(_) => "Symlink",
            StoreObjectId::Tombstone(_) => "Tombstone",
            StoreObjectId::Step(_) => "Step",
            StoreObjectId::RepositoryView(_) => "RepositoryView",
            StoreObjectId::Conflict(_) => "Conflict",
            StoreObjectId::Product(_) => "Product",
        },
        Reference::File(_) => "File",
        Reference::Origin(_) => "Step",
        Reference::Row("spaces", ..) => "Space",
        Reference::Row("layers", ..) => "Layer",
        Reference::Row("markers", ..) => "Marker",
        Reference::Row("releases", ..) => "Release",
        Reference::Row("worktrees", ..) => "Worktree",
        Reference::Row(..) => "metadata row",
        Reference::History(..) => "Operation",
    }
}

/// Every reference a batch's records, entities and current View make,
/// checked once its rows are written: a record or a File registered in the
/// Store (`registered` and `file`, which also answer for the batch's own), a
/// metadata row in SQLite.
pub(crate) fn check_batch(
    connection: &Connection,
    batch: &WriteBatch,
    registered: impl Fn(&StoreObjectId) -> Result<bool>,
    file: impl Fn(&FileId) -> Result<bool>,
    history: impl Fn(u8, &str) -> Result<bool>,
) -> Result<()> {
    let mut references = Vec::new();
    for object in batch.canonical_objects() {
        references.extend(object_references(object)?);
    }
    for record in batch.entity_records() {
        references.extend(entity_references(record));
    }
    for mutation in batch.mutations() {
        match mutation {
            StoreMutation::RepositoryView(change) => {
                references.push(Reference::Record(StoreObjectId::RepositoryView(
                    change.new_view_id().clone(),
                )));
            }
            StoreMutation::OperationHeads(change) => {
                references.extend(change.new_head_ids().iter().map(Reference::operation));
            }
            StoreMutation::WorktreeActiveOperation(change) => {
                references.push(Reference::operation(change.new_operation_id()));
            }
        }
    }
    // Each reference once: the observations of an import all name its
    // Operation, whose record is read and decoded to be checked.
    let mut checked = std::collections::HashSet::new();
    for reference in references.iter().filter(|value| checked.insert(*value)) {
        let present = match reference {
            Reference::Record(id) => registered(id)?,
            Reference::File(id) => file(id)?,
            Reference::Origin(_) => true,
            Reference::Row(table, column, id) => row_exists(connection, table, column, id)
                .map_err(|error| StoreError::Backend {
                    message: error.to_string(),
                })?,
            Reference::History(code, id) => history(*code, id)?,
        };
        if !present {
            let id = match reference {
                Reference::Record(id) => id.to_string(),
                Reference::File(id) => id.to_string(),
                Reference::Origin(id) => id.to_string(),
                Reference::Row(_, _, id) | Reference::History(_, id) => id.clone(),
            };
            return Err(StoreError::NotFound {
                kind: label(reference),
                id,
            });
        }
    }
    Ok(())
}
