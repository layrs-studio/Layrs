//! A linear history deeper than the server walks below one root.
use crate::{endpoint::applied, installation::rows_read};
use layrs_client_core::native_scm::{NativeRemote, NativeWorkspace};
use layrs_core::{
    projection::{PathSemantics, ProjectionSelection},
    scm::{RepoPath, SpaceId},
};
use layrs_sync::v3::LayerMutationMode;
use sqlx::PgPool;
use std::path::{Path, PathBuf};
use tokio::runtime::Handle;

const STEPS: usize = 300;
/// The same in every Step.
const GUIDES: [&str; 2] = ["docs/guide/one", "docs/guide/two"];

/// The local history alone, which needs no server.
pub fn prepare(source: PathBuf) -> NativeWorkspace {
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), "0").unwrap();
    std::fs::create_dir_all(source.join("docs/guide")).unwrap();
    for path in GUIDES {
        std::fs::write(source.join(path), path).unwrap();
    }
    let workspace = NativeWorkspace::initialize(&source, "Long history").unwrap();
    for step in 1..STEPS {
        std::fs::write(source.join("file"), step.to_string()).unwrap();
        workspace.capture().unwrap();
    }
    workspace
}

/// The statements that admitted the Steps of `space`: PostgreSQL numbers them
/// in the rows they write.
fn admissions(database: &PgPool, space: &SpaceId) -> i64 {
    let statements = "SELECT count(DISTINCT cmin::text) FROM space_steps WHERE space_id=$1";
    let statements = sqlx::query_scalar(statements).bind(space.as_str());
    let statements = statements.fetch_one(database);
    Handle::current().block_on(statements).unwrap()
}

/// The Fetch Plans of `space`, and the objects of its Object Plans.
fn planned(database: &PgPool, space: &SpaceId) -> (i64, i64) {
    let counts = "SELECT (SELECT count(*) FROM fetch_plans WHERE space_id=$1),\
        (SELECT count(*) FROM object_plan_items JOIN object_plans USING(plan_id) WHERE space_id=$1)";
    let counts = sqlx::query_as(counts).bind(space.as_str());
    Handle::current()
        .block_on(counts.fetch_one(database))
        .unwrap()
}

fn read(database: &PgPool, tables: &[&str]) -> i64 {
    Handle::current().block_on(rows_read(database, tables))
}

pub fn run(
    remote: &NativeRemote,
    [database, owner]: [&PgPool; 2],
    workspace: &NativeWorkspace,
    source: &Path,
    target: &Path,
) {
    let space = remote
        .provision(workspace, "long-history", "long-history", None)
        .unwrap()
        .space_id;
    applied(remote.publish(workspace, LayerMutationMode::Advance));
    assert_eq!(admissions(database, &space), 1);

    // From here on, nothing is asked for again, nor object by object.
    let (_, first) = planned(database, &space);
    std::fs::create_dir(target).unwrap();
    let clone = remote.clone_into(target, &space, "Long history").unwrap();
    std::fs::write(source.join("file"), "last").unwrap();
    let before = read(database, &["steps"]);
    applied(remote.publish(workspace, LayerMutationMode::Advance));
    let steps = read(database, &["steps"]) - before;
    assert!(steps < 32, "{steps} Steps read to add one");
    assert!(remote.receive(&clone).unwrap().materialized);
    assert_eq!(std::fs::read(target.join("file")).unwrap(), b"last");
    assert_eq!(
        clone.state().unwrap().view.layer_heads(),
        workspace.state().unwrap().view.layer_heads()
    );
    // A chunk, its manifest and a Tree.
    assert_eq!(planned(database, &space), (0, first + 3));
    partial_clone(
        remote,
        [database, owner],
        &space,
        &clone,
        &target.with_extension("partial"),
    );
    late_branch(remote, workspace, source, &clone, target);
}

/// Work that left the Layer a hundred Steps ago joins its present head: the
/// server walks down to where it left.
fn late_branch(
    remote: &NativeRemote,
    workspace: &NativeWorkspace,
    source: &Path,
    clone: &NativeWorkspace,
    target: &Path,
) {
    for step in 0..100 {
        std::fs::write(source.join("file"), format!("newer {step}")).unwrap();
        workspace.capture().unwrap();
    }
    applied(remote.publish(workspace, LayerMutationMode::Advance));
    std::fs::write(target.join("late"), "late").unwrap();
    let receipt = applied(remote.publish(clone, LayerMutationMode::Integrate));
    let mut heads = [workspace, clone].map(|workspace| {
        let state = workspace.state().unwrap();
        state.view.layer_heads()[0].step_ids()[0].clone()
    });
    heads.sort();
    let view = receipt.view_result.as_ref().unwrap();
    assert_eq!(view.layer_results[0].resulting_heads, heads);
}

/// Files of the last Step cost the folders above them, each asked for once:
/// neither the history below that Step nor what the Space holds elsewhere.
fn partial_clone(
    remote: &NativeRemote,
    [database, owner]: [&PgPool; 2],
    space: &SpaceId,
    clone: &NativeWorkspace,
    target: &Path,
) {
    let step = clone.state().unwrap().view.layer_heads()[0].step_ids()[0].clone();
    let guides = GUIDES.map(|path| RepoPath::parse(path).unwrap());
    let guides = ProjectionSelection::selected(guides.into(), vec![], PathSemantics::CaseSensitive);
    std::fs::create_dir(target).unwrap();
    // PostgreSQL would read the whole tables if it last saw them almost empty.
    let analyze = sqlx::query("ANALYZE canonical_object_edges, step_parents");
    Handle::current().block_on(analyze.execute(owner)).unwrap();
    let tables = ["canonical_object_edges", "step_parents"];
    let before = read(database, &tables);
    remote
        .clone_projection_selected_into(target, space, &step, &guides.unwrap())
        .unwrap();
    let read = read(database, &tables) - before;
    for path in GUIDES {
        assert_eq!(std::fs::read_to_string(target.join(path)).unwrap(), path);
    }
    // The Step, its root, `docs`, `docs/guide` and the two files.
    assert_eq!(planned(database, space).0, 6);
    assert!(read < STEPS as i64, "{read} rows read");
}
