//! Deterministic cancellation while a real authenticated TLS download is in flight.
use crate::{endpoint::applied, gate::Gate};
use layrs_client_core::native_scm::{
    NativeRemote, NativeRemoteError, NativeTransferCancelStatus, NativeTransferControl,
    NativeWorkspace,
};
use layrs_sync::v3::LayerMutationMode;
use std::path::Path;

/// Holds the next download of new Steps at `gate`.
fn hold_download(gate: &Gate) {
    gate.arm(axum::http::Method::POST, "/step-closures");
}
pub fn run(remote: &NativeRemote, root: &Path, gate: &Gate) {
    let source_root = root.join("cancel-source");
    let dest = root.join("cancel-destination");
    std::fs::create_dir_all(&source_root).unwrap();
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(source_root.join("contents.txt"), b"before cancellation").unwrap();
    let source = NativeWorkspace::initialize(&source_root, "Cancellation fixture").unwrap();
    let project = remote
        .provision(&source, "cancellation", "cancellation", None)
        .unwrap();
    applied(remote.publish(&source, LayerMutationMode::Advance));
    let control = NativeTransferControl::new();
    hold_download(gate);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            remote.clone_into_cancellable(&dest, &project.space_id, "Clone cancellation", &control)
        });
        gate.wait("client did not reach an actual download");
        assert_eq!(
            control.request_cancel(),
            NativeTransferCancelStatus::CancelRequested
        );
        gate.resume();
        assert!(matches!(
            worker.join().unwrap(),
            Err(NativeRemoteError::Cancelled)
        ));
    });
    assert!(!dest.join(".layrs").exists());
    assert!(
        std::fs::read_dir(&dest).unwrap().next().is_none(),
        "cancelled clone leaves target untouched"
    );
    let destination = remote
        .clone_into_cancellable(
            &dest,
            &project.space_id,
            "Clone retry",
            &NativeTransferControl::new(),
        )
        .unwrap();
    std::fs::write(source_root.join("contents.txt"), b"after cancellation").unwrap();
    source.capture().unwrap();
    applied(remote.publish(&source, LayerMutationMode::Advance));
    let before = destination.state().unwrap();
    let control = NativeTransferControl::new();
    hold_download(gate);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| remote.receive_cancellable(&destination, &control));
        gate.wait("client did not reach an actual download");
        assert_eq!(
            control.request_cancel(),
            NativeTransferCancelStatus::CancelRequested
        );
        gate.resume();
        assert!(matches!(
            worker.join().unwrap(),
            Err(NativeRemoteError::Cancelled)
        ));
    });
    assert_eq!(
        destination.state().unwrap().operation.id(),
        before.operation.id()
    );
    assert_eq!(destination.state().unwrap().view, before.view);
    assert_eq!(
        std::fs::read(dest.join("contents.txt")).unwrap(),
        b"before cancellation"
    );
    // User edits made during download must be refused before any capture/commit.
    let control = NativeTransferControl::new();
    hold_download(gate);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| remote.receive_cancellable(&destination, &control));
        gate.wait("client did not reach an actual download");
        std::fs::write(dest.join("contents.txt"), b"user edit during HTTP").unwrap();
        gate.resume();
        assert!(matches!(
            worker.join().unwrap(),
            Err(NativeRemoteError::Invalid(_))
        ));
    });
    assert_eq!(
        destination.state().unwrap().operation.id(),
        before.operation.id()
    );
    assert_eq!(
        std::fs::read(dest.join("contents.txt")).unwrap(),
        b"user edit during HTTP"
    );
    assert!(
        remote
            .receive_cancellable(&destination, &NativeTransferControl::new())
            .is_err()
    );
    assert_eq!(
        destination.state().unwrap().operation.id(),
        before.operation.id()
    );
    std::fs::write(dest.join("contents.txt"), b"before cancellation").unwrap();
    remote
        .receive_cancellable(&destination, &NativeTransferControl::new())
        .unwrap();
    assert_eq!(
        std::fs::read(dest.join("contents.txt")).unwrap(),
        b"after cancellation"
    );
    // A concurrent native write succeeds during HTTP, then stale receive refuses
    // to replace that new user Operation after regaining its journal lock.
    std::fs::write(source_root.join("contents.txt"), b"third server revision").unwrap();
    source.capture().unwrap();
    applied(remote.publish(&source, LayerMutationMode::Advance));
    let control = NativeTransferControl::new();
    hold_download(gate);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| remote.receive_cancellable(&destination, &control));
        gate.wait("client did not reach an actual download");
        std::fs::write(dest.join("local.txt"), b"concurrent local capture").unwrap();
        destination.capture().unwrap();
        let operation = destination.state().unwrap().operation.id().clone();
        gate.resume();
        assert!(worker.join().unwrap().is_err());
        assert_eq!(destination.state().unwrap().operation.id(), &operation);
    });
    assert_eq!(
        std::fs::read(dest.join("local.txt")).unwrap(),
        b"concurrent local capture"
    );
    eprintln!(
        "TLS cancellation: in-flight clone/receive cancelled before mutation, clean retry, dirty/stale refusal without implicit capture, concurrent native write during HTTP passed"
    );
}
