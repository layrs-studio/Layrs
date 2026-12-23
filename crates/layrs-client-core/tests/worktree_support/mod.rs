#![allow(dead_code)]
use layrs_client_core::native_scm::*;
use layrs_core::scm::*;
use layrs_store_local::scm_v1;
use std::{fs, path::PathBuf};
use temp_dir::TempDir;

#[path = "../temp_dir/mod.rs"]
pub mod temp_dir;

pub struct Fixture(pub TempDir);
impl Fixture {
    pub fn new() -> Self {
        Self(TempDir::new("worktree-safety"))
    }
    pub fn directory(&self, name: &str) -> PathBuf {
        self.0.directory(name)
    }
    pub fn primary(&self) -> NativeWorkspace {
        let root = self.directory("primary");
        fs::write(root.join("same.txt"), b"base\0bytes").unwrap();
        NativeWorkspace::initialize(root, "Worktree safety").unwrap()
    }
    pub fn secondary(&self, primary: &NativeWorkspace) -> NativeWorkspace {
        let state = own(primary);
        primary
            .create_worktree(
                self.directory("secondary"),
                state.active_layer_id().unwrap(),
                state.base_step_id().unwrap(),
            )
            .unwrap()
    }
}
pub fn own(workspace: &NativeWorkspace) -> WorktreeViewState {
    workspace
        .state()
        .unwrap()
        .view
        .worktrees()
        .iter()
        .find(|w| w.worktree_id() == workspace.worktree_id())
        .unwrap()
        .clone()
}
pub fn assert_clean(workspace: &NativeWorkspace, protected: &[StepId]) {
    let report =
        scm_v1::fsck_existing(workspace.store_root(), scm_v1::FsckOptions::default()).unwrap();
    assert!(report.is_clean(), "{:?}", report.findings);
    assert!(!report.is_truncated());
    for step in protected {
        assert!(!report
            .gc_reachability
            .unreachable_objects
            .contains(&step.to_string()));
    }
}
