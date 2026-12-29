use super::super::write_batch::receipt_key;
use super::*;

const OTHER_DIGEST: [u8; 32] = [0; 32];

fn digest_bytes(digest: &str) -> Vec<u8> {
    let hex = digest.strip_prefix("blake3:").unwrap();
    (0..32)
        .map(|at| u8::from_str_radix(&hex[2 * at..2 * at + 2], 16).unwrap())
        .collect()
}

/// A batch that moves the Worktree from one Operation to another.
fn batch(id: &WorktreeId, transaction: &str, before: &str, after: &str) -> WriteBatch {
    WriteBatch::new(
        layrs_store::scm::TransactionId::new(transaction).unwrap(),
        vec![],
        vec![],
        vec![],
        vec![StoreMutation::WorktreeActiveOperation(
            layrs_store::scm::WorktreeActiveOperationCas::new(
                id.clone(),
                OperationId::parse(before).unwrap(),
                OperationId::parse(after).unwrap(),
            )
            .unwrap(),
        )],
    )
    .unwrap()
}

fn activation_batch(id: &WorktreeId) -> WriteBatch {
    let transaction = "transaction:journal-activation";
    batch(id, transaction, "operation:before", "operation:active")
}

fn capture_batch(id: &WorktreeId) -> WriteBatch {
    let transaction = "transaction:journal-boundary";
    batch(id, transaction, "operation:active", "operation:after")
}

fn step() -> StepId {
    StepId::parse(format!("blake3:{}", "0".repeat(64))).unwrap()
}

fn registration() -> OperationId {
    OperationId::parse("operation:before").unwrap()
}

/// A Store of its own, whose journal takes `limit` records.
struct Fixture {
    root: PathBuf,
    store_root: PathBuf,
    identity: String,
    metadata: String,
    store_id: StoreId,
    worktree_id: WorktreeId,
    limit: usize,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new(name: &str, limit: usize) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("layrs-vfs-{name}-{}-{next}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let store_root = root.join("store");
        let store_id = StoreId::parse(format!("store:{name}")).unwrap();
        drop(super::super::init(&store_root, store_id.clone()).unwrap());
        let identity = |path: &Path| PinnedDirectory::open(path).unwrap().identity_token();
        Self {
            identity: identity(&store_root),
            metadata: identity(&store_root.join("metadata")),
            worktree_id: WorktreeId::parse(format!("worktree:{name}")).unwrap(),
            root,
            store_root,
            store_id,
            limit,
        }
    }

    fn open_from(&self, identity: &str, create: bool) -> io::Result<VfsRecovery> {
        VfsRecovery::acquire_bounded(
            &self.store_root,
            identity,
            &self.metadata,
            &self.store_id,
            &self.worktree_id,
            create,
            self.limit,
        )
    }

    fn open(&self) -> io::Result<VfsRecovery> {
        self.open_from(&self.identity, false)
    }

    /// A journal of 6 records, up to the published locator.
    fn published(&self) -> VfsRecovery {
        let mut journal = self.open_from(&self.identity, true).unwrap();
        for event in [
            VfsEvent::Reserved { locator: vec![1] },
            VfsEvent::Registered,
            VfsEvent::ProviderPrepared { ticket: vec![2] },
            VfsEvent::ProviderPopulated,
            VfsEvent::ControlPrepared { control: vec![3] },
            VfsEvent::LocatorPublished { control: vec![3] },
        ] {
            journal.append(event, &NoVfsJournalFaults).unwrap();
        }
        journal
    }

    /// A journal of 8 records, whose activation the Store accepted.
    fn activated(&self) -> VfsRecovery {
        let mut journal = self.published();
        let batch = activation_batch(&self.worktree_id);
        journal
            .prepare_activation(&batch, &step(), &registration(), &NoVfsJournalFaults)
            .unwrap();
        self.accept(&batch);
        let resolved = journal.resolve_activation(&NoVfsJournalFaults).unwrap();
        assert_eq!(resolved, Some(true));
        journal
    }

    fn prepare_capture(&self, journal: &mut VfsRecovery) -> io::Result<VfsCaptureIntent> {
        let batch = capture_batch(&self.worktree_id);
        journal.prepare_capture(&batch, &step(), &NoVfsJournalFaults)
    }

    /// The receipt of `batch`, as its acceptance leaves it.
    fn accept(&self, batch: &WriteBatch) {
        self.write(
            "INSERT INTO applied_transactions(request_digest,receipt,transaction_key) VALUES(?1,?2,?3)",
            &batch.transaction_id().to_string(),
            &digest_bytes(&batch.request_digest().to_string()),
            &ApplyBatchReceipt::new(batch).to_bytes(),
        );
    }

    fn replace_receipt(&self, transaction_id: &str, digest: &[u8], receipt: &[u8]) {
        self.write(
            "UPDATE applied_transactions SET request_digest=?1,receipt=?2 WHERE transaction_key=?3",
            transaction_id,
            digest,
            receipt,
        );
    }

    fn write(&self, statement: &str, transaction_id: &str, digest: &[u8], receipt: &[u8]) {
        let store = super::super::open_exclusive(&self.store_root).unwrap();
        let connection = store.begin_write_connection().unwrap();
        let changed = connection
            .execute(
                statement,
                rusqlite::params![digest, receipt, receipt_key(transaction_id)],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }
}

#[test]
fn a_prepared_transaction_leaves_room_for_its_acknowledgment() {
    let id = WorktreeId::parse("worktree:capacity").unwrap();
    let capture = capture_batch(&id);
    let transaction_id = capture.transaction_id().to_string();
    let intent = VfsCaptureIntent {
        transaction_id: transaction_id.clone(),
        request_digest: capture.request_digest().to_string(),
        operation_id: registration(),
        step_id: step(),
        receipt: ApplyBatchReceipt::new(&capture),
    };
    let activation = VfsActivationIntent {
        transaction_id: transaction_id.clone(),
        request_digest: capture.request_digest().to_string(),
        operation_id: registration(),
        step_id: step(),
        expected_registration_operation_id: registration(),
        receipt: ApplyBatchReceipt::new(&capture),
    };
    for prepared in [
        VfsEvent::CapturePrepared { intent },
        VfsEvent::ActivationPrepared { intent: activation },
    ] {
        assert!(require_capacity(65_534, MAX_RECORDS, &prepared).is_ok());
        assert!(require_capacity(65_535, MAX_RECORDS, &prepared).is_err());
    }
    for accepted in [false, true] {
        let transaction_id = transaction_id.clone();
        for resolved in [
            VfsEvent::CaptureResolved {
                transaction_id: transaction_id.clone(),
                accepted,
            },
            VfsEvent::ActivationResolved {
                transaction_id,
                accepted,
            },
        ] {
            assert!(require_capacity(65_535, MAX_RECORDS, &resolved).is_ok());
            assert!(require_capacity(65_536, MAX_RECORDS, &resolved).is_err());
        }
    }
}

#[test]
fn an_activation_needs_its_exact_receipt_at_each_replay() {
    let fixture = Fixture::new("activation", 12);
    let mut journal = fixture.published();
    let batch = activation_batch(&fixture.worktree_id);
    let prepare = |journal: &mut VfsRecovery, registration: &OperationId| {
        journal.prepare_activation(&batch, &step(), registration, &NoVfsJournalFaults)
    };
    let foreign = OperationId::parse("operation:foreign").unwrap();
    assert!(prepare(&mut journal, &foreign).is_err());
    assert_eq!(journal.next_sequence, 6);
    journal.record_limit = 7;
    assert!(prepare(&mut journal, &registration()).is_err());
    assert_eq!(journal.next_sequence, 6);
    journal.record_limit = 12;
    prepare(&mut journal, &registration()).unwrap();
    drop(journal); // Before acceptance: replay may only return to the original registration.
    let mut journal = fixture.open().unwrap();
    let resolved = journal.resolve_activation(&NoVfsJournalFaults).unwrap();
    assert_eq!(resolved, Some(false));
    assert_eq!(journal.state().phase, VfsPhase::LocatorPublished);
    assert!(journal.state().provider_capture_baseline().is_none());
    let expected = prepare(&mut journal, &registration()).unwrap();
    fixture.accept(&batch);
    drop(journal); // After acceptance, before acknowledgment: exact Operation survives.
    let baseline = Some((&expected.operation_id, &expected.step_id));
    let mut journal = fixture.open().unwrap();
    let resolved = journal.resolve_activation(&NoVfsJournalFaults).unwrap();
    assert_eq!(resolved, Some(true));
    assert_eq!(journal.state().provider_capture_baseline(), baseline);
    let sequence = journal.next_sequence;
    let resolved = journal.resolve_activation(&NoVfsJournalFaults).unwrap();
    assert_eq!(resolved, None);
    assert_eq!(journal.next_sequence, sequence);
    drop(journal);
    let journal = fixture.open().unwrap();
    assert_eq!(journal.state().provider_capture_baseline(), baseline);
    drop(journal);
    let receipt = expected.receipt.to_bytes();
    fixture.replace_receipt(&expected.transaction_id, &OTHER_DIGEST, &receipt);
    assert!(
        fixture.open().is_err(),
        "acknowledged activation still requires the exact receipt on reopen"
    );
}

/// A receipt that does not decode exactly fails closed and leaves the capture
/// pending; the exact one resolves it, and each replay asks for it again.
#[test]
fn a_capture_needs_its_exact_receipt() {
    let fixture = Fixture::new("receipt", 12);
    let mut journal = fixture.activated();
    let activated = journal.state().provider_capture_baseline();
    assert_eq!(
        activated.map(|(operation, _)| operation.as_str()),
        Some("operation:active")
    );
    let expected = fixture.prepare_capture(&mut journal).unwrap();
    let pending = journal.state().provider_capture_baseline();
    assert_eq!(
        pending.map(|(operation, _)| operation.as_str()),
        Some("operation:active")
    );
    let id = &expected.transaction_id;
    let digest = digest_bytes(&expected.request_digest);
    let exact = expected.receipt.to_bytes();
    // The counts end 8 bytes before the end (the tag follows them).
    let head = exact.len() - 8;
    let mut padded = exact[..head].to_vec();
    padded[head - 1] |= 0x80;
    padded.push(0);
    padded.extend_from_slice(&exact[head..]);
    let mut versioned = exact.clone();
    versioned[0] = 2;
    let mut other = serde_json::to_value(&expected.receipt).unwrap();
    other["mutationCount"] = serde_json::json!(99);
    let other: ApplyBatchReceipt = serde_json::from_value(other).unwrap();
    fixture.accept(&capture_batch(&fixture.worktree_id));
    for (digest, damaged) in [
        (&digest[..], &padded),
        (&digest, &versioned),
        (&digest, &other.to_bytes()),
        (&OTHER_DIGEST, &exact),
    ] {
        fixture.replace_receipt(id, digest, damaged);
        assert!(
            journal.resolve_capture(&NoVfsJournalFaults).is_err(),
            "{damaged:?}"
        );
        assert_eq!(journal.next_sequence, 9);
        assert!(journal.state().pending_capture.is_some());
    }
    fixture.replace_receipt(id, &digest, &exact);
    let resolved = journal.resolve_capture(&NoVfsJournalFaults).unwrap();
    assert_eq!(resolved, Some(true));
    assert!(journal.state().pending_capture.is_none());
    drop(journal);
    let baseline = Some((&expected.operation_id, &expected.step_id));
    let mut journal = fixture.open().unwrap();
    assert_eq!(journal.state().provider_capture_baseline(), baseline);
    let resolved = journal.resolve_capture(&NoVfsJournalFaults).unwrap();
    assert_eq!(resolved, None);
    drop(journal);
    fixture.replace_receipt(id, &OTHER_DIGEST, &exact);
    assert!(
        fixture.open().is_err(),
        "an acknowledged capture still requires the exact receipt on reopen"
    );
    fixture.replace_receipt(id, &digest, &exact);
    let journal = fixture.open().unwrap();
    assert_eq!(journal.state().provider_capture_baseline(), baseline);
}

#[test]
fn a_full_journal_refuses_captures_and_keeps_its_way_out() {
    // One slot is left: not enough for a capture and its acknowledgment.
    let fixture = Fixture::new("full", 9);
    let mut journal = fixture.activated();
    assert!(fixture.prepare_capture(&mut journal).is_err());
    assert_eq!(journal.next_sequence, 8);
    assert!(journal.state().pending_capture.is_none());
    drop(journal);
    let mut journal = fixture.open().unwrap();
    assert!(fixture.prepare_capture(&mut journal).is_err());
    let error = journal.ensure_capture_capacity().unwrap_err();
    assert!(error.to_string().contains("recovery export"));
    // Endpoint renewal is not an event and must remain available to recovery.
    journal
        .publish_endpoint("00000000-0000-0000-0000-000000000001", b"recovery endpoint")
        .unwrap();
    // Exhaustion never prevents the independent verified-copy export path
    // or changes unaccepted dirty bytes. Native tests separately cover the
    // provider checkpoint feeding this same export writer.
    let dirty = b"unaccepted dirty bytes must survive a full journal";
    let dirty_path = fixture.root.join("dirty.txt");
    std::fs::write(&dirty_path, dirty).unwrap();
    let mut export =
        VfsExportWriter::create(&fixture.root, "00000000-0000-0000-0000-000000000003").unwrap();
    export
        .write_file(
            &layrs_core::scm::RepoPath::parse("dirty.txt").unwrap(),
            &layrs_core::scm::FileId::from_bytes(dirty),
            dirty.len() as u64,
            &mut |output| output.write_all(&std::fs::read(&dirty_path)?),
        )
        .unwrap();
    let exported = export.finish(br#"{"complete":true}"#).unwrap();
    assert_eq!(std::fs::read(exported.join("dirty.txt")).unwrap(), dirty);
    assert_eq!(std::fs::read(&dirty_path).unwrap(), dirty);
    drop(journal);
    assert_eq!(fixture.open().unwrap().next_sequence, 8);
    assert!(fixture.open_from("foreign-root", false).is_err());
}

#[test]
fn a_capture_without_a_receipt_is_given_up() {
    let fixture = Fixture::new("abandoned", 12);
    let mut journal = fixture.activated();
    fixture.prepare_capture(&mut journal).unwrap();
    drop(journal);
    let mut journal = fixture.open().unwrap();
    assert!(journal.state().pending_capture.is_some());
    let resolved = journal.resolve_capture(&NoVfsJournalFaults).unwrap();
    assert_eq!(resolved, Some(false));
    assert!(journal.state().pending_capture.is_none());
    assert!(journal.state().last_accepted.is_none());
}

#[test]
fn journal_context_preserves_native_error_kind_and_source() {
    let error = Err::<(), _>(io::Error::from_raw_os_error(5))
        .journal_context("reopen private container")
        .unwrap_err();
    assert_eq!(error.kind(), io::Error::from_raw_os_error(5).kind());
    assert!(error.to_string().contains("reopen private container"));
    let context = error
        .get_ref()
        .unwrap()
        .downcast_ref::<JournalIoError>()
        .unwrap();
    assert_eq!(context.source.raw_os_error(), Some(5));
}

#[test]
fn metadata_read_waits_for_typed_writer_contention_and_rechecks_identity() {
    let root = std::env::temp_dir().join(format!(
        "layrs-vfs-contention-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
    let store_root = root.join("store");
    let store_id = StoreId::parse("store:vfs-contention-test").unwrap();
    drop(super::super::init(&store_root, store_id.clone()).unwrap());
    let identity = PinnedDirectory::open(&store_root).unwrap().identity_token();
    let metadata = PinnedDirectory::open(&store_root.join("metadata"))
        .unwrap()
        .identity_token();
    let writer = super::super::open_exclusive(&store_root).unwrap();
    let (contended_tx, contended_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let (reader_root, reader_identity, reader_metadata, reader_store_id) =
            (&store_root, &identity, &metadata, &store_id);
        let reader = scope.spawn(move || {
            let store =
                open_bound_store_wait(reader_root, reader_identity, reader_metadata, &mut || {
                    contended_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                })
                .unwrap();
            assert_eq!(store.store_id(), reader_store_id);
            store.verify_filesystem_identity().unwrap();
        });
        // This handshake fires only after the actual typed failed open.
        contended_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(writer);
        release_tx.send(()).unwrap();
        reader.join().unwrap();
    });
    let mut retried = false;
    assert!(
        open_bound_store_wait(&store_root, "wrong-root", &metadata, &mut || {
            retried = true;
        })
        .is_err()
    );
    assert!(!retried, "identity failures must not be retried");
    assert!(
        open_bound_store_wait(&store_root, &identity, "wrong-metadata", &mut || {
            retried = true;
        })
        .is_err()
    );
    assert!(!retried);
    assert_eq!(root.parent(), Some(std::env::temp_dir().as_path()));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_creation_skips_no_event() {
    let creation = [
        VfsEvent::Reserved { locator: vec![1] },
        VfsEvent::Registered,
        VfsEvent::ProviderPrepared { ticket: vec![2] },
        VfsEvent::ProviderPopulated,
        VfsEvent::ControlPrepared { control: vec![3] },
        VfsEvent::LocatorPublished { control: vec![3] },
    ];
    let mut state = None;
    for (at, event) in creation.iter().enumerate() {
        for skipped in &creation[at + 1..] {
            assert!(transition(state.as_ref(), skipped).is_err(), "{skipped:?}");
        }
        let next = transition(state.as_ref(), event).unwrap();
        if next.phase == VfsPhase::ControlPrepared {
            let other = VfsEvent::LocatorPublished { control: vec![4] };
            assert!(
                transition(Some(&next), &other).is_err(),
                "publication must retain the prepared native identity"
            );
        }
        state = Some(next);
    }
    let state = state.unwrap();
    assert_eq!(state.phase, VfsPhase::LocatorPublished);
    assert_eq!(state.ticket, Some(vec![2]));
    let (transaction_id, accepted) = ("foreign".to_owned(), true);
    let resolved = VfsEvent::CaptureResolved {
        transaction_id,
        accepted,
    };
    for event in [VfsEvent::ProviderPopulated, resolved] {
        assert!(transition(Some(&state), &event).is_err());
    }
}

#[test]
fn short_staged_record_never_becomes_authority_and_host_lease_is_exclusive() {
    struct Short;
    impl VfsJournalFaults for Short {
        fn write_staged(&self, output: &mut dyn Write, bytes: &[u8]) -> io::Result<()> {
            output.write_all(&bytes[..bytes.len() / 2])?;
            Err(io::Error::other("injected short journal write"))
        }
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("layrs-vfs-journal-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let store_root = root.join("store");
    let store_id = StoreId::parse(format!("store:journal-{nonce}")).unwrap();
    let worktree_id = WorktreeId::parse(format!("worktree:journal-{nonce}")).unwrap();
    drop(super::super::init(&store_root, store_id.clone()).unwrap());
    let identity = PinnedDirectory::open(&store_root).unwrap().identity_token();
    let metadata = PinnedDirectory::open(&store_root.join("metadata"))
        .unwrap()
        .identity_token();
    assert!(
        VfsRecovery::create(
            &store_root,
            &identity,
            &metadata,
            &store_id,
            &worktree_id,
            vec![1, 2],
            &Short
        )
        .is_err()
    );
    assert!(VfsRecovery::open(&store_root, &identity, &metadata, &store_id, &worktree_id).is_err());
    let journal = VfsRecovery::create(
        &store_root,
        &identity,
        &metadata,
        &store_id,
        &worktree_id,
        vec![3, 4],
        &NoVfsJournalFaults,
    )
    .unwrap();
    assert!(VfsRecovery::open(&store_root, &identity, &metadata, &store_id, &worktree_id).is_err());
    drop(journal);
    let mut journal =
        VfsRecovery::open(&store_root, &identity, &metadata, &store_id, &worktree_id).unwrap();
    assert_eq!(journal.state().locator, vec![3, 4]);
    journal
        .append(VfsEvent::Registered, &NoVfsJournalFaults)
        .unwrap();
    let endpoint_id = "00000000-0000-0000-0000-000000000001";
    journal
        .publish_endpoint(endpoint_id, b"private endpoint test")
        .unwrap();
    assert_eq!(
        VfsRecovery::read_endpoint(
            &store_root,
            &identity,
            &metadata,
            &store_id,
            &worktree_id,
            endpoint_id,
        )
        .unwrap(),
        b"private endpoint test"
    );
    assert!(
        journal
            .append(
                VfsEvent::CaptureResolved {
                    transaction_id: "forged".into(),
                    accepted: true
                },
                &NoVfsJournalFaults
            )
            .is_err()
    );
    drop(journal);
    let record = store_root
        .join("metadata/vfs-v1")
        .join(
            blake3::hash(worktree_id.as_str().as_bytes())
                .to_hex()
                .as_str(),
        )
        .join("00000000000.json");
    std::fs::write(record, b"broken journal").unwrap();
    assert!(VfsRecovery::open(&store_root, &identity, &metadata, &store_id, &worktree_id).is_err());
    // Only this test's unique disposable root is removed; never a provider root.
    assert_eq!(root.parent(), Some(std::env::temp_dir().as_path()));
    std::fs::remove_dir_all(root).unwrap();
}
