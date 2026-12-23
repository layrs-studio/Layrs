use super::*;

#[test]
fn every_journal_boundary_is_idempotently_restartable() {
    for (index, point) in [
        RecoveryFaultPoint::AfterCreateCommit,
        RecoveryFaultPoint::AfterPrepareCommit,
        RecoveryFaultPoint::AfterClaimCommit,
        RecoveryFaultPoint::BeforeTerminalCommit,
        RecoveryFaultPoint::AfterTerminalCommit,
    ]
    .into_iter()
    .enumerate()
    {
        let root = initialize(&format!("fault-{index}"), &["worktree:one"]);
        let mut store = open_exclusive(&root.0).unwrap();
        let faults = Arc::new(FailOnce::new(point));
        let mut recovery = NativeRecovery::with_fault_injector(&mut store, faults).unwrap();
        let candidate = plan(
            &format!("recovery:fault-{index}"),
            &format!("idem:fault-{index}"),
            "worktree:one",
            "fault.txt",
            RecoveryType::Materialize,
        );
        let created = recovery.create(&candidate);
        if point == RecoveryFaultPoint::AfterCreateCommit {
            assert_eq!(created.unwrap_err().code(), "recovery_injected_fault");
            assert_eq!(
                recovery.create(&candidate).unwrap(),
                MutationOutcome::Replayed
            );
        } else {
            created.unwrap();
        }
        let prepared = recovery.prepare(candidate.id(), &preparation(Some("fault.txt"), false), 11);
        if point == RecoveryFaultPoint::AfterPrepareCommit {
            assert_eq!(prepared.unwrap_err().code(), "recovery_injected_fault");
            recovery
                .prepare(candidate.id(), &preparation(Some("fault.txt"), false), 11)
                .unwrap();
        } else {
            prepared.unwrap();
        }
        let claimed = recovery.claim(candidate.id(), "runner", 12, 100);
        let leases = if point == RecoveryFaultPoint::AfterClaimCommit {
            assert_eq!(claimed.unwrap_err().code(), "recovery_injected_fault");
            let replayed = recovery.claim(candidate.id(), "runner", 12, 100).unwrap();
            assert_eq!(replayed.outcome, MutationOutcome::Replayed);
            replayed.leases
        } else {
            claimed.unwrap().leases
        };
        let mut complete = || {
            recovery.complete(
                candidate.id(),
                "runner",
                &leases,
                json!({"done": true}),
                &[applied("fault.txt")],
                13,
            )
        };
        let completed = complete();
        if matches!(
            point,
            RecoveryFaultPoint::BeforeTerminalCommit | RecoveryFaultPoint::AfterTerminalCommit
        ) {
            assert_eq!(completed.unwrap_err().code(), "recovery_injected_fault");
            complete().unwrap();
        } else {
            completed.unwrap();
        }
        assert!(recovery.list_pending().unwrap().is_empty());
    }
}
