mod temp_dir;
use layrs_client_core::native_scm::{execute_workspace, NativeWorkspace, WorkspaceAction};
use layrs_core::scm::StepId;
use std::fs;
use temp_dir::TempDir;

#[test]
fn captured_files_remain_readable_after_reopen_without_changing_the_checkout() {
    let root = std::env::temp_dir().join(format!("layrs-step-diff-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let workspace = NativeWorkspace::initialize(&root, "Captured files").unwrap();
    std::fs::write(root.join("test.txt"), b"hello captured file").unwrap();
    execute_workspace(&root, WorkspaceAction::CaptureAutomatic).unwrap();
    let reopened = NativeWorkspace::open(&root).unwrap();
    let before = reopened.state().unwrap();
    assert!(reopened.working_diff().unwrap().is_empty());
    let step = before.view.layer_heads()[0].step_ids()[0].clone();
    let reply = execute_workspace(
        &root,
        WorkspaceAction::StepDiff {
            step: step.clone(),
            parent: None,
        },
    )
    .unwrap();
    assert_eq!(reply["stepId"], step.as_str());
    assert_eq!(reply["changes"][0]["path"], "test.txt");
    assert_eq!(reply["changes"][0]["status"], "added");
    assert_eq!(reopened.state().unwrap().operation, before.operation);
    assert_eq!(
        std::fs::read(root.join("test.txt")).unwrap(),
        b"hello captured file"
    );

    // A caller cannot substitute a Step that belongs only to another Space.
    let other = root.join("unrelated");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("private.txt"), b"private other project").unwrap();
    let foreign = NativeWorkspace::initialize(&other, "Other project").unwrap();
    let foreign_step = foreign.state().unwrap().view.layer_heads()[0].step_ids()[0].clone();
    assert!(execute_workspace(
        &root,
        WorkspaceAction::StepDiff {
            step: foreign_step.clone(),
            parent: None
        }
    )
    .is_err());
    assert!(execute_workspace(
        &root,
        WorkspaceAction::StepDiff {
            step,
            parent: Some(foreign_step)
        }
    )
    .is_err());
    assert_eq!(reopened.state().unwrap().operation, before.operation);
    drop(reopened);
    drop(workspace);
    drop(foreign);
    assert_eq!(root.parent(), Some(std::env::temp_dir().as_path()));
    std::fs::remove_dir_all(root).unwrap();
}

fn head(workspace: &NativeWorkspace) -> StepId {
    workspace.state().unwrap().view.layer_heads()[0].step_ids()[0].clone()
}

/// The text shown depends on what changed, not on the size of the project.
#[test]
fn a_small_change_shows_its_text_in_a_large_project() {
    let root = TempDir::new("small-change");
    let note = root.directory("folder").join("note.txt");
    fs::write(root.join("large.bin"), vec![7; 9 * 1024 * 1024]).unwrap();
    fs::write(&note, b"one\n").unwrap();
    let workspace = NativeWorkspace::initialize(&root.0, "Large project").unwrap();
    workspace.capture().unwrap();
    let first = head(&workspace);
    fs::write(&note, b"two\n").unwrap();
    let working = workspace.working_diff().unwrap();
    workspace.capture().unwrap();
    let step = workspace.step_diff(&head(&workspace), None).unwrap();
    let restored = workspace.preview_restore_step(&first, None).unwrap();
    for (changes, inserted) in [
        (working, "two\n"),
        (step, "two\n"),
        (restored.changes, "one\n"),
    ] {
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "folder/note.txt");
        let lines = changes[0].text_diff.as_ref().expect("the changed text");
        assert!(lines
            .iter()
            .any(|line| line.op == "insert" && line.text == inserted));
    }
}

#[test]
fn a_step_diff_names_each_changed_path_whatever_its_folder_became() {
    let root = TempDir::new("step-diff-kinds");
    fs::write(root.directory("same").join("a"), b"same").unwrap();
    fs::write(root.directory("folder").join("a"), b"in a folder").unwrap();
    fs::write(root.join("file"), b"a file").unwrap();
    let workspace = NativeWorkspace::initialize(&root.0, "Kinds").unwrap();
    workspace.capture().unwrap();
    fs::remove_dir_all(root.join("folder")).unwrap();
    fs::write(root.join("folder"), b"now a file").unwrap();
    fs::remove_file(root.join("file")).unwrap();
    fs::write(root.directory("file").join("a"), b"now in a folder").unwrap();
    workspace.capture().unwrap();
    let changes = workspace.step_diff(&head(&workspace), None).unwrap();
    let named: Vec<_> = changes
        .iter()
        .map(|change| (change.path.as_str(), change.status))
        .collect();
    assert_eq!(
        named,
        [
            ("file", "deleted"),
            ("file/a", "added"),
            ("folder", "added"),
            ("folder/a", "deleted"),
        ]
    );
}
