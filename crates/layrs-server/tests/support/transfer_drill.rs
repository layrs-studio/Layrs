use crate::endpoint::applied;
use layrs_client_core::native_scm::{NativeRemote, NativeWorkspace};
use layrs_core::scm::{SpaceId, StepId};
use layrs_sync::v3::{LayerMutationMode, MAX_CLOSURE_FILE_BYTES};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{io::Write, path::Path};

/// A published project whose file is downloaded by itself: a Chunk of 1 MiB,
/// then a small one.
pub fn one_large_file(remote: &NativeRemote, root: &Path, name: &str) -> (SpaceId, StepId) {
    let directory = root.join(name);
    std::fs::create_dir(&directory).unwrap();
    let length = MAX_CLOSURE_FILE_BYTES as usize + SMALL_CHUNK;
    let bytes: Vec<u8> = (0..length).map(|n| ((n * 37) % 251) as u8).collect();
    std::fs::write(directory.join("asset.bin"), bytes).unwrap();
    let workspace = NativeWorkspace::initialize(&directory, name).unwrap();
    let space = remote
        .provision(&workspace, name, name, None)
        .unwrap()
        .space_id;
    applied(remote.publish(&workspace, LayerMutationMode::Advance));
    let step = workspace.state().unwrap().view.layer_heads()[0].step_ids()[0].clone();
    (space, step)
}
const SMALL_CHUNK: usize = 64 * 1024;
/// Cut in half four times, the large Chunk is all that is interrupted.
pub const INTERRUPTED_BYTES: usize = 2 * SMALL_CHUNK;

pub fn run(
    remote: &NativeRemote,
    root: &Path,
    interrupted: &AtomicUsize,
    resumed: &AtomicUsize,
    minimum: &AtomicUsize,
) {
    let (space, step) = one_large_file(remote, root, "transfer-resume");
    minimum.store(INTERRUPTED_BYTES, Ordering::SeqCst);
    let expected = remote.fetch_step_files(&space, &step).unwrap();
    interrupted.store(1, Ordering::SeqCst);
    assert_eq!(
        remote
            .fetch_step_files(&space, &step)
            .expect("interrupted download must resume verified bytes"),
        expected
    );
    assert_eq!(interrupted.load(Ordering::SeqCst), 0);
    assert!(
        resumed.load(Ordering::SeqCst) > 0,
        "a retry must request only the missing suffix"
    );
    interrupted.store(4, Ordering::SeqCst);
    assert!(
        remote.fetch_step_files(&space, &step).is_err(),
        "repeated disconnects must exhaust a finite retry budget"
    );
    assert_eq!(interrupted.load(Ordering::SeqCst), 0);
    assert_eq!(remote.fetch_step_files(&space, &step).unwrap(), expected);
    minimum.store(0, Ordering::SeqCst);
}

pub fn large_file(
    remote: &NativeRemote,
    root: &Path,
    interrupted: &AtomicUsize,
    minimum: &AtomicUsize,
) {
    use layrs_store_local::scm_v1::checkout::CheckoutContent;
    let directory = root.join("transfer-large-file");
    std::fs::create_dir(&directory).unwrap();
    let mut file = std::fs::File::create(directory.join("asset.bin")).unwrap();
    let mut digest = blake3::Hasher::new();
    for index in 0..256 {
        let block = [(index % 251) as u8; 64 * 1024];
        file.write_all(&block).unwrap();
        digest.update(&block);
    }
    drop(file);
    let workspace = NativeWorkspace::initialize(&directory, "Large transfer").unwrap();
    let provision = remote
        .provision(&workspace, "transfer-tests", "asset", None)
        .unwrap();
    applied(remote.publish(&workspace, LayerMutationMode::Advance));
    let step = workspace.state().unwrap().view.layer_heads()[0].step_ids()[0].clone();
    // Native capture currently chunks files at 64 KiB. Select a chunk rather
    // than the small Step/Tree/manifest that precedes it in this fetch.
    minimum.store(32 * 1024, Ordering::SeqCst);
    interrupted.store(1, Ordering::SeqCst);
    let download_started = std::time::Instant::now();
    let files = remote.fetch_step_files(&provision.space_id, &step).unwrap();
    let download_ms = download_started.elapsed().as_millis();
    assert_eq!(
        interrupted.load(Ordering::SeqCst),
        0,
        "large chunk interruption was exercised"
    );
    minimum.store(0, Ordering::SeqCst);
    let asset = files
        .iter()
        .find(|entry| entry.path == "asset.bin")
        .unwrap();
    let CheckoutContent::File { bytes, .. } = &asset.content else {
        panic!("file expected")
    };
    assert_eq!(bytes.len(), 16 * 1024 * 1024);
    assert_eq!(blake3::hash(bytes), digest.finalize());
    assert!(workspace.working_diff().unwrap().is_empty());
    eprintln!(
        "Native TLS interrupted file transfer: 16 MiB, {download_ms} ms, exact final digest, bounded ranged object downloads"
    );
}
