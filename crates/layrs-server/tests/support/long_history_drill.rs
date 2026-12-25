//! A linear history deeper than the server walks below one root.
use crate::endpoint::applied;
use layrs_client_core::native_scm::{NativeRemote, NativeWorkspace};
use layrs_core::scm::SpaceId;
use layrs_sync::v3::LayerMutationMode;
use sqlx::PgPool;
use std::path::{Path, PathBuf};
use tokio::runtime::Handle;

const STEPS: usize = 300;

/// The local history alone, which needs no server.
pub fn prepare(source: PathBuf) -> NativeWorkspace {
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), "0").unwrap();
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

pub fn run(
    remote: &NativeRemote,
    database: &PgPool,
    workspace: &NativeWorkspace,
    source: &Path,
    target: &Path,
) {
    let space = remote
        .provision(workspace, "long-history", "long-history")
        .unwrap()
        .space_id;
    applied(remote.publish(workspace, LayerMutationMode::Advance));
    assert_eq!(admissions(database, &space), 1);

    // From here on, nothing is asked for again, nor object by object.
    let (_, first) = planned(database, &space);
    std::fs::create_dir(target).unwrap();
    let clone = remote.clone_into(target, &space, "Long history").unwrap();
    std::fs::write(source.join("file"), "last").unwrap();
    applied(remote.publish(workspace, LayerMutationMode::Advance));
    assert!(remote.receive(&clone).unwrap().materialized);
    assert_eq!(std::fs::read(target.join("file")).unwrap(), b"last");
    assert_eq!(
        clone.state().unwrap().view.layer_heads(),
        workspace.state().unwrap().view.layer_heads()
    );
    // A chunk, its manifest and a Tree.
    assert_eq!(planned(database, &space), (0, first + 3));
}
