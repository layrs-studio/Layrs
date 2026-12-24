//! A linear history deeper than the server walks below one root.
use crate::endpoint::applied;
use layrs_client_core::native_scm::{NativeRemote, NativeWorkspace};
use layrs_sync::v3::LayerMutationMode;
use std::path::{Path, PathBuf};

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

pub fn run(remote: &NativeRemote, workspace: &NativeWorkspace, source: &Path, target: &Path) {
    let space = remote
        .provision(workspace, "long-history", "long-history")
        .unwrap()
        .space_id;
    applied(remote.publish(workspace, LayerMutationMode::Advance));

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
}
