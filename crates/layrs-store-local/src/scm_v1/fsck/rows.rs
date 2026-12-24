//! The relational form of Trees, Steps, Views and history records, which the
//! Store keeps only in packs: the audit writes it into its temporary tables
//! and checks references and roots over it in SQL.

use layrs_core::scm::RepositoryView;
use layrs_store::scm::{CanonicalObject, CanonicalProduct, EntityRecord, Result, StoreError};
use rusqlite::{Connection, params};

use crate::scm_v1::repository::{enum_name, run, sql_backend};

/// The edges and rows of one object.
pub(super) fn insert_object(connection: &Connection, object: &CanonicalObject) -> Result<()> {
    match object {
        CanonicalObject::Tree(v) => {
            for (i, e) in v.entries().iter().enumerate() {
                let target = e.target();
                let id = target
                    .tree_id()
                    .map(ToString::to_string)
                    .or_else(|| target.conflict_id().map(ToString::to_string))
                    .or_else(|| target.symlink_id().map(ToString::to_string))
                    .or_else(|| target.tombstone_id().map(ToString::to_string));
                if let Some(id) = id {
                    edge(connection, v.id().as_str(), "tree_entry", i, &id)?;
                }
            }
        }
        CanonicalObject::Step(v) => {
            run(
                connection,
                "INSERT OR IGNORE INTO steps(step_id,root_tree_id,parent_count) VALUES(?1,?2,?3)",
                params![
                    v.id().as_str(),
                    v.root_tree_id().as_str(),
                    v.parent_step_ids().len()
                ],
            )?;
            for (i, p) in v.parent_step_ids().iter().enumerate() {
                run(
                    connection,
                    "INSERT OR IGNORE INTO step_parents(step_id,parent_step_id,ordinal) VALUES(?1,?2,?3)",
                    params![v.id().as_str(), p.as_str(), i],
                )?;
                edge(connection, v.id().as_str(), "step_parent", i, p.as_str())?;
            }
            edge(
                connection,
                v.id().as_str(),
                "step_tree",
                0,
                v.root_tree_id().as_str(),
            )?;
        }
        CanonicalObject::RepositoryView(v) => insert_view_rows(connection, v)?,
        CanonicalObject::Product(v) => insert_product_edges(connection, v)?,
        _ => {}
    }
    Ok(())
}

fn insert_product_edges(connection: &Connection, value: &CanonicalProduct) -> Result<()> {
    for (index, dependency) in value.direct_dependencies().iter().enumerate() {
        edge(
            connection,
            value.id().as_str(),
            "product_dependency",
            index,
            dependency.as_str(),
        )?;
    }
    Ok(())
}

fn insert_view_rows(c: &Connection, v: &RepositoryView) -> Result<()> {
    run(
        c,
        "INSERT OR IGNORE INTO repository_views(repository_view_id,space_id) VALUES(?1,?2)",
        params![v.id().as_str(), v.space_id().as_str()],
    )?;
    let mut edge_ordinal = 0_usize;
    for h in v.layer_heads() {
        for (i, s) in h.step_ids().iter().enumerate() {
            run(
                c,
                "INSERT OR IGNORE INTO repository_view_layer_heads(repository_view_id,layer_id,step_id,ordinal) VALUES(?1,?2,?3,?4)",
                params![v.id().as_str(), h.layer_id().as_str(), s.as_str(), i],
            )?;
            edge(c, v.id().as_str(), "view_step", edge_ordinal, s.as_str())?;
            edge_ordinal += 1;
        }
    }
    for (i, m) in v.marker_ids().iter().enumerate() {
        run(
            c,
            "INSERT OR IGNORE INTO repository_view_markers(repository_view_id,marker_id,ordinal) VALUES(?1,?2,?3)",
            params![v.id().as_str(), m.as_str(), i],
        )?;
    }
    for (i, r) in v.release_ids().iter().enumerate() {
        run(
            c,
            "INSERT OR IGNORE INTO repository_view_releases(repository_view_id,release_id,ordinal) VALUES(?1,?2,?3)",
            params![v.id().as_str(), r.as_str(), i],
        )?;
    }
    for (i, w) in v.worktrees().iter().enumerate() {
        run(
            c,
            "INSERT OR IGNORE INTO repository_view_worktrees(repository_view_id,worktree_id,active_layer_id,base_step_id,materialized_tree_id,status,ordinal) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                v.id().as_str(),
                w.worktree_id().as_str(),
                w.active_layer_id().map(|x| x.as_str()),
                w.base_step_id().map(|x| x.as_str()),
                w.materialized_tree_id().map(|x| x.as_str()),
                enum_name(w.status())?,
                i
            ],
        )?;
    }
    Ok(())
}

/// The rows of one Operation or StepObservation.
pub(super) fn insert_history(c: &Connection, record: &EntityRecord) -> Result<()> {
    match record {
        EntityRecord::Operation(v) => {
            run(
                c,
                "INSERT OR IGNORE INTO operations(operation_id,space_id,resulting_view_id,operation_kind,actor_id,device_id) VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    v.id().as_str(),
                    v.space_id().as_str(),
                    v.resulting_view_id().as_str(),
                    enum_name(v.kind())?,
                    v.actor_id().map(|x| x.as_str()),
                    v.device_id().map(|x| x.as_str())
                ],
            )?;
            for (i, p) in v.parent_operation_ids().iter().enumerate() {
                run(
                    c,
                    "INSERT OR IGNORE INTO operation_parents(operation_id,parent_operation_id,ordinal) VALUES(?1,?2,?3)",
                    params![v.id().as_str(), p.as_str(), i],
                )?;
            }
            for (i, r) in v.rewrite_map().iter().enumerate() {
                run(
                    c,
                    "INSERT OR IGNORE INTO operation_rewrites(operation_id,old_step_id,ordinal) VALUES(?1,?2,?3)",
                    params![v.id().as_str(), r.old_step_id().as_str(), i],
                )?;
                for (j, n) in r.new_step_ids().iter().enumerate() {
                    run(
                        c,
                        "INSERT OR IGNORE INTO operation_rewrite_targets(operation_id,old_step_id,new_step_id,ordinal) VALUES(?1,?2,?3,?4)",
                        params![v.id().as_str(), r.old_step_id().as_str(), n.as_str(), j],
                    )?;
                }
            }
        }
        EntityRecord::StepObservation(v) => {
            run(
                c,
                "INSERT OR IGNORE INTO step_observations(observation_id,step_id,space_id,operation_id,worktree_id,actor_id,device_id) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    v.id().as_str(),
                    v.step_id().as_str(),
                    v.space_id().map(|x| x.as_str()),
                    v.operation_id().map(|x| x.as_str()),
                    v.worktree_id().map(|x| x.as_str()),
                    v.actor_id().map(|x| x.as_str()),
                    v.device_id().map(|x| x.as_str())
                ],
            )?;
        }
        _ => {}
    }
    Ok(())
}

fn edge(c: &Connection, s: &str, k: &str, i: usize, t: &str) -> Result<()> {
    let inserted = run(
        c,
        "INSERT OR IGNORE INTO object_edges(source_object_id,target_object_id,edge_kind,ordinal) VALUES(?1,?2,?3,?4)",
        params![s, t, k, i],
    )?;
    if inserted == 0 {
        // An existing edge must have this very target.
        let existing: String = c
            .prepare_cached(
                "SELECT target_object_id FROM object_edges WHERE source_object_id=?1 AND edge_kind=?2 AND ordinal=?3",
            )
            .and_then(|mut statement| statement.query_row(params![s, k, i], |row| row.get(0)))
            .map_err(sql_backend)?;
        if existing != t {
            return Err(StoreError::Corruption {
                message: format!("object edge {s}:{k}[{i}] points to {existing}, expected {t}"),
            });
        }
    }
    Ok(())
}
