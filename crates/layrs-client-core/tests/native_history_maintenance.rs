mod temp_dir;

use layrs_client_core::native_scm::*;
use layrs_store_local::scm_v1::{maintain_explicit, MaintenanceOutcome};
use std::fs;
use temp_dir::TempDir;

/// A page asked for before new Steps and a maintenance pass goes on after them
/// where it stopped: a cursor names a history sequence, which consolidation
/// copies.
#[test]
fn history_pages_go_on_across_a_consolidation() {
    let dir = TempDir::new("history-maintenance");
    let write = |text: &str| fs::write(dir.0.join("file"), text).unwrap();
    write("0");
    let workspace = NativeWorkspace::initialize(&dir.0, "Paged").unwrap();
    for n in 1..=4 {
        write(&n.to_string());
        workspace.capture().unwrap();
    }
    let steps = |cursor: Option<&StepHistoryCursor>, limit| {
        workspace
            .step_history("@layer:main", cursor, limit, None, &Default::default())
            .unwrap()
    };
    let operations = |cursor: Option<&OperationHistoryCursor>, limit| {
        workspace
            .operation_history(cursor, limit, "", &Default::default())
            .unwrap()
    };
    let (all_steps, all_operations) = (steps(None, 100), operations(None, 100));
    let (first_steps, first_operations) = (steps(None, 2), operations(None, 2));

    write("later");
    workspace.capture().unwrap();
    assert!(matches!(
        maintain_explicit(workspace.store_root()).unwrap(),
        MaintenanceOutcome::Consolidated { .. }
    ));

    let rest = steps(first_steps.next.as_ref(), 100);
    assert_eq!(rest.observation_snapshot, all_steps.observation_snapshot);
    assert_eq!([first_steps.steps, rest.steps].concat(), all_steps.steps);
    let mut observations = first_steps.observations;
    observations.extend(rest.observations);
    assert_eq!(observations, all_steps.observations);
    let rest = operations(first_operations.next.as_ref(), 100);
    assert_eq!(
        [first_operations.operations, rest.operations].concat(),
        all_operations.operations
    );
}
