//! History records in packs, their sequences, and the replay receipts.
use super::*;

/// The durable horizon: a batch's pack is registered before the batch is
/// validated, so its records could be taken for durable ones. A new Step whose
/// parent is missing must still be refused, not found in its own pack and taken
/// as durable: admitted (the admission closure would refuse it too) or only
/// carried.
#[test]
fn a_new_step_is_never_read_back_from_its_own_batch() {
    for admit in [true, false] {
        let root = TestRoot::new("horizon");
        create(&root.0, "horizon");
        let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
        let (lane, batch) = Lane::begin("horizon", &files);
        let mut repository = NativeScmRepository::new(&root.0);
        repository.apply_batch(&batch).unwrap();
        let tree = Tree::new(vec![]).unwrap();
        let missing = StepId::parse(format!("blake3:{}", "e".repeat(64))).unwrap();
        let orphan = Step::new(vec![missing], tree.id().clone()).unwrap();
        let objects = vec![
            CanonicalObject::Tree(tree),
            CanonicalObject::Step(orphan.clone()),
        ];
        let orphaned = if admit {
            admitting("horizon-orphan", lane.space.id(), objects)
        } else {
            carrying("horizon-orphan", objects)
        };
        let error = repository.apply_batch(&orphaned).unwrap_err();
        assert_eq!(error.code(), "not_found", "admitted {admit}: {error:?}");
        assert_eq!(repository.get_step(orphan.id()).unwrap(), None);
        drop(repository);
        assert_fsck_clean(&root.0);
    }
}

/// A replayed batch places no history record and takes no sequence (its receipt
/// decides): the clock stays dense, as fsck checks.
#[test]
fn a_replay_takes_no_history_sequence() {
    let root = TestRoot::new("replay-sequence");
    create(&root.0, "replay-sequence");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("replay-sequence", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    assert!(repository.apply_batch(&batch).unwrap().was_replay());
    let capture = lane.capture(&files, vec![]);
    repository.apply_batch(&capture).unwrap();
    assert!(repository.apply_batch(&capture).unwrap().was_replay());
    drop(repository);
    assert_fsck_clean(&root.0);
}

/// A replay is decided by its receipt, even when the pack holding the batch's
/// history is lost; it places no record and the clock does not move.
#[test]
fn a_replay_beside_its_lost_history_pack_takes_no_sequence() {
    let root = TestRoot::new("replay-lost");
    create(&root.0, "replay-lost");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (_lane, batch) = Lane::begin("replay-lost", &files);
    apply(&root.0, &batch);
    let clock = || -> i64 {
        sql(&root.0)
            .query_row("SELECT next_sequence FROM history_clock", [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    let before = clock();
    lose_pack(&root.0, 0);
    let mut repository = NativeScmRepository::new(&root.0);
    assert!(repository.apply_batch(&batch).unwrap().was_replay());
    drop(repository);
    assert_eq!(clock(), before);
}

/// An Operation id the Store holds names one payload forever: a batch carrying
/// other bytes under it is refused.
#[test]
fn an_operation_id_keeps_its_payload() {
    let root = TestRoot::new("operation-payload");
    create(&root.0, "operation-payload");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (lane, batch) = Lane::begin("operation-payload", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let original = operation_of(&batch);
    let other = Operation::new(
        original.id().clone(),
        lane.space.id().clone(),
        vec![],
        original.resulting_view_id().clone(),
        OperationKind::Initialize,
        "Another summary",
        vec![],
        None,
        None,
        timestamp(),
        Metadata::empty(),
    )
    .unwrap();
    let conflicting = WriteBatch::new(
        TransactionId::new("transaction:operation-payload-other").unwrap(),
        vec![],
        vec![EntityRecord::Operation(other)],
        vec![],
        vec![],
    )
    .unwrap();
    assert!(repository.apply_batch(&conflicting).is_err());
    assert_eq!(
        repository.get_operation(original.id()).unwrap(),
        Some(original)
    );
    drop(repository);
    assert_fsck_clean(&root.0);
}

/// Replaces the first block of a pack image that `edit` changes (keeping its
/// raw length) by a valid block of the same geometry: recompressed to its
/// stored length (padded with a skippable zstd frame), its stored checksum
/// recomputed. Whether it found one.
fn replace_block(image: &mut [u8], edit: impl Fn(&mut [u8]) -> bool) -> bool {
    for block in read_pack(image).0 {
        let mut raw = block.raw(image);
        if !edit(&mut raw) {
            continue;
        }
        let stored_len = block.stored_len;
        let replacement = if block.flags & 1 != 0 {
            raw
        } else {
            let Some(mut bytes) = (1..=19)
                .map(|level| zstd::bulk::compress(&raw, level).unwrap())
                .find(|bytes| bytes.len() == stored_len || bytes.len() + 8 <= stored_len)
            else {
                continue;
            };
            if bytes.len() < stored_len {
                let pad = stored_len - bytes.len() - 8;
                bytes.extend_from_slice(&0x184D_2A50_u32.to_le_bytes());
                bytes.extend_from_slice(&(pad as u32).to_le_bytes());
                bytes.extend(std::iter::repeat_n(0_u8, pad));
            }
            assert_eq!(zstd::bulk::decompress(&bytes, block.raw_len).unwrap(), raw);
            bytes
        };
        assert_eq!(replacement.len(), stored_len);
        let end = block.start + stored_len;
        image[block.start..end].copy_from_slice(&replacement);
        image[end..end + 8].copy_from_slice(&blake3::hash(&replacement).as_bytes()[..8]);
        return true;
    }
    false
}

/// Replaces, in a pack image, the block holding an Operation and a
/// StepObservation: the Operation's summary changes case (its id and
/// canonical form stay valid). Whether it found one.
fn replace_history_block(image: &mut [u8]) -> bool {
    // Binary records: the Operation's summary "Capture" is a text value (tag 5,
    // length 7), the observation's id is text too.
    let summary = b"\x05\x07Capture";
    let observation = b"observation:replaced-block";
    replace_block(image, |raw| {
        let Some(found) = raw.windows(summary.len()).position(|w| w == summary) else {
            return false;
        };
        if !raw.windows(observation.len()).any(|w| w == observation) {
            return false;
        }
        raw[found + 2] ^= 0x20;
        true
    })
}

/// A history record's bytes are committed by its block's registered hash, not
/// by a per-record digest. A block replaced by a valid one of the same
/// geometry, its stored checksum recomputed, is refused by the point read, the
/// Space query, fsck (its history visit, by key) and consolidation (maintenance
/// of pack files, a batch's own consolidation of inline packs), which never
/// retires the damaged pack.
#[test]
fn a_history_block_replaced_by_a_valid_one_is_refused() {
    for inline in [false, true] {
        let root = TestRoot::new("replaced-block");
        create(&root.0, "replaced-block");
        // No batch consolidates until the block is damaged.
        set_consolidation_budget(&root.0, Some(1));
        if inline {
            set_inline_pack_limit(&root.0, None);
        }
        let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
        let (mut lane, batch) = Lane::begin("replaced-block", &files);
        let mut repository = NativeScmRepository::new(&root.0);
        repository.apply_batch(&batch).unwrap();
        let capture = lane.capture(&files, vec![]);
        let (operation, step) = (operation_of(&capture).id().clone(), step_of(&capture));
        let id = "observation:replaced-block";
        let observation = observation(id, &step, lane.space.id(), Some(&operation));
        let capture = recording_too(&capture, observation);
        repository.apply_batch(&capture).unwrap();
        for _ in 0..3 {
            repository
                .apply_batch(&lane.capture(&files, vec![]))
                .unwrap();
        }
        drop(repository);
        assert_fsck_clean(&root.0);
        let mut replaced = None;
        if inline {
            let connection = sql(&root.0);
            let images: Vec<(i64, Vec<u8>)> = connection
                .prepare("SELECT pack_seq,image FROM cas_pack_inline")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            for (seq, mut image) in images {
                if replace_history_block(&mut image) {
                    connection
                        .execute(
                            "UPDATE cas_pack_inline SET image=?1 WHERE pack_seq=?2",
                            rusqlite::params![image, seq],
                        )
                        .unwrap();
                    replaced = Some(seq.to_string());
                    break;
                }
            }
            connection
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
        } else {
            for name in registered_packs(&root.0) {
                let path = root.0.join("objects/packs").join(&name);
                let mut image = fs::read(&path).unwrap();
                if replace_history_block(&mut image) {
                    fs::write(&path, &image).unwrap();
                    replaced = Some(name.clone());
                    break;
                }
            }
        }
        let damaged = replaced.expect("a block holding the Operation");
        let still_registered = || {
            let column = if inline { "pack_seq" } else { "name" };
            sql(&root.0)
                .query_row(
                    &format!("SELECT count(*) FROM cas_packs WHERE CAST({column} AS TEXT)=?1"),
                    [&damaged],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
                == 1
        };
        forget_loaded_packs();
        let repository = NativeScmRepository::new(&root.0);
        assert!(
            repository.get_operation(&operation).is_err(),
            "point read, inline {inline}"
        );
        drop(repository);
        let store = open(&root.0).unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        assert!(
            reader
                .observation_projection(lane.space.id(), None)
                .is_err(),
            "Space query, inline {inline}"
        );
        drop(reader);
        let key = blake3::Hash::from(history_key(11, operation.as_str()));
        let key = format!("blake3:{}", key.to_hex());
        // The audit reports the block once and fails its history records
        // only: the Step beside them in the block still passes its id.
        let scrub = NativeCas::open(&store).unwrap().scrub().unwrap();
        let messages: Vec<&str> = scrub
            .issues
            .iter()
            .map(|issue| issue.message.as_str())
            .collect();
        assert_eq!(
            messages
                .iter()
                .filter(|message| message.contains("registered hash")
                    && !message.starts_with("history:"))
                .count(),
            1,
            "scrub, inline {inline}: {messages:#?}"
        );
        assert!(
            messages
                .iter()
                .all(|message| !message.contains(&step.to_string()[7..])),
            "scrub, inline {inline}: {messages:#?}"
        );
        // Every other issue is a history record's: no content record of the
        // block fails on its hash.
        assert!(
            messages
                .iter()
                .all(|message| message.starts_with("history:")
                    || (message.contains("registered hash") && !message.contains("history:"))),
            "scrub, inline {inline}: {messages:#?}"
        );
        assert!(
            messages.iter().any(|message| message.contains(&key[7..])),
            "scrub, inline {inline}: {messages:#?}"
        );
        drop(store);
        // fsck: its audit reports the block, its history visit the Operation by
        // its key; the pack's index, and so its keys row, are sound.
        let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == FsckFindingCode::CasCorruption
                    && finding.entity_id.as_deref() == Some(key.as_str())),
            "fsck, inline {inline}: {:#?}",
            report.findings
        );
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == FsckFindingCode::CasCorruption
                    && finding.path.is_some()
                    && finding.message.contains("registered hash")),
            "fsck, inline {inline}: {:#?}",
            report.findings
        );
        assert!(
            report
                .findings
                .iter()
                .all(|finding| finding.code != FsckFindingCode::CasPackKeysMismatch),
            "fsck, inline {inline}: {:#?}",
            report.findings
        );
        // fsck reports the block itself too, and never the Step.
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == FsckFindingCode::CasCorruption
                    && finding
                        .object_id
                        .as_deref()
                        .is_some_and(|object| object.starts_with("block "))),
            "fsck, inline {inline}: {:#?}",
            report.findings
        );
        assert!(
            report
                .findings
                .iter()
                .all(|finding| finding.object_id.as_deref() != Some(step.to_string().as_str())),
            "fsck, inline {inline}: {:#?}",
            report.findings
        );
        let packs_before = registered_packs(&root.0).len();
        if inline {
            // A batch's own consolidation takes the inline tail once it holds
            // eight packs: the damaged pack is left out, the others
            // consolidate.
            set_consolidation_budget(&root.0, None);
            let mut repository = NativeScmRepository::new(&root.0);
            for _ in 0..4 {
                repository
                    .apply_batch(&lane.capture(&files, vec![]))
                    .unwrap();
            }
            drop(repository);
        } else {
            // The pass that finds the damaged pack abandons and leaves it
            // out from then on; the next consolidates the others.
            let outcome = maintain(&root.0).unwrap();
            assert!(
                matches!(outcome, MaintenanceOutcome::Abandoned),
                "maintenance found the damaged pack: {outcome:?}"
            );
            let again = maintain(&root.0).unwrap();
            assert!(
                matches!(again, MaintenanceOutcome::Consolidated { .. }),
                "maintenance consolidated the others: {again:?}"
            );
        }
        let written = if inline { 4 } else { 0 };
        assert!(
            registered_packs(&root.0).len() < packs_before + written,
            "nothing consolidated, inline {inline}"
        );
        forget_loaded_packs();
        assert!(
            still_registered(),
            "consolidation retired the damaged pack, inline {inline}"
        );
        let repository = NativeScmRepository::new(&root.0);
        assert!(
            repository.get_operation(&operation).is_err(),
            "consolidation must not bless the block, inline {inline}"
        );
    }
}

/// A catalog keeps the consolidated blocks it reads (256 KiB raw), so paging a Space's history decompresses each block
/// once, not once per record.
#[test]
fn history_paging_decompresses_each_consolidated_block_once() {
    let root = TestRoot::new("paging-blocks");
    create(&root.0, "paging-blocks");
    set_consolidation_budget(&root.0, Some(1));
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("paging-blocks", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let capture = lane.capture(&files, vec![]);
    let step = step_of(&capture);
    repository.apply_batch(&capture).unwrap();
    // Enough observations to fill several consolidated blocks.
    const OBSERVATIONS: usize = 12_000;
    for chunk in 0..4 {
        let observations = (0..OBSERVATIONS / 4)
            .map(|n| {
                let id = format!("observation:paging-{chunk}-{n}");
                observation(&id, &step, lane.space.id(), None)
            })
            .collect();
        repository
            .apply_batch(
                &WriteBatch::new(
                    TransactionId::new(format!("transaction:paging-{chunk}")).unwrap(),
                    vec![],
                    observations,
                    vec![],
                    vec![],
                )
                .unwrap(),
            )
            .unwrap();
    }
    drop(repository);
    let MaintenanceOutcome::Consolidated { .. } = maintain(&root.0).unwrap() else {
        panic!("nothing consolidated");
    };
    forget_loaded_packs();
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let before = blocks_read_on_this_thread();
    let projection = reader
        .observation_projection(lane.space.id(), None)
        .unwrap();
    let read = blocks_read_on_this_thread() - before;
    assert_eq!(
        projection.by_step.values().map(Vec::len).sum::<usize>(),
        OBSERVATIONS
    );
    // Exactly the blocks holding the Space's observations and the observed
    // Step's record, each read once (from the packs' metadata).
    let step_key = step.digest_bytes();
    let (mut holding, mut touched) = (0, 0);
    for name in registered_packs(&root.0) {
        let image = fs::read(root.0.join("objects/packs").join(name)).unwrap();
        let mut blocks = record_blocks(&image, 12, None);
        holding += blocks.len();
        blocks.extend(record_blocks(&image, 6, Some(&step_key)));
        touched += blocks.len();
    }
    assert!(holding >= 2, "{holding}");
    assert_eq!(
        read, touched,
        "{read} blocks read for {OBSERVATIONS} observations"
    );
    drop(reader);
    drop(store);
    assert_fsck_clean(&root.0);
}

/// The receipt key of a transaction id that is not `transaction:` plus a
/// canonical UUID: byte 0, then the id.
fn text_receipt_key(id: &str) -> Vec<u8> {
    assert!(!id.contains('-') || !id.starts_with("transaction:") || id.len() != 48);
    [&[0_u8][..], id.as_bytes()].concat()
}

/// A `transaction:` plus canonical UUID id is kept as 17 bytes, its replay
/// finds it, and fsck refuses the same id kept as text (a replay would never
/// find it).
#[test]
fn uuid_transaction_keys_take_17_bytes() {
    let root = TestRoot::new("receipt-key");
    create(&root.0, "receipt-key");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (_lane, batch) = Lane::begin("receipt-key", &files);
    let id = "transaction:6ccbc9ff-adb0-4197-9558-03206afcf1e5";
    let batch = under(&batch, id);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    assert!(repository.apply_batch(&batch).unwrap().was_replay());
    drop(repository);
    let keys = || -> Vec<Vec<u8>> {
        sql(&root.0)
            .prepare("SELECT transaction_key FROM applied_transactions")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let mut uuid = vec![1_u8];
    uuid.extend([
        0x6c, 0xcb, 0xc9, 0xff, 0xad, 0xb0, 0x41, 0x97, 0x95, 0x58, 0x03, 0x20, 0x6a, 0xfc, 0xf1,
        0xe5,
    ]);
    assert_eq!(keys(), [uuid.clone()]);
    assert_fsck_clean(&root.0);
    // The schema refuses a UUID key of another length or an unknown tag.
    let connection = sql(&root.0);
    for bad in [&uuid[..16], &[2, 0x74][..], &[0][..]] {
        assert!(
            connection
                .execute("UPDATE applied_transactions SET transaction_key=?1", [bad],)
                .is_err(),
            "{bad:?}"
        );
    }
    // Text keys: the id's alphabet, at most 255 bytes, never the UUID
    // shape (that id's text form).
    for bad in [
        [&[0_u8][..], id.as_bytes()].concat(),
        [&[0_u8][..], b"transaction:a b"].concat(),
        [&[0_u8][..], "t".repeat(256).as_bytes()].concat(),
        vec![0, 0],
        [&[0_u8][..], b"a\0b"].concat(),
    ] {
        assert!(
            connection
                .execute("UPDATE applied_transactions SET transaction_key=?1", [&bad])
                .is_err(),
            "{bad:?}"
        );
    }
    // Another UUID's key: the same content under that id is corruption
    // (the receipt's tag binds the id it was written for).
    let moved = "transaction:6ccbc9ff-adb0-4197-9558-03206afcf1e6";
    let mut moved_key = uuid.clone();
    moved_key[16] = 0xe6;
    connection
        .execute(
            "UPDATE applied_transactions SET transaction_key=?1",
            [&moved_key],
        )
        .unwrap();
    connection
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    let same_content = under(&batch, moved);
    assert_eq!(
        NativeScmRepository::new(&root.0)
            .apply_batch(&same_content)
            .unwrap_err()
            .code(),
        "corruption"
    );
    // The same id as text, forged past the schema's checks: fsck reports
    // the key and the missing receipt.
    connection
        .execute_batch("PRAGMA ignore_check_constraints = ON")
        .unwrap();
    connection
        .execute(
            "UPDATE applied_transactions SET transaction_key=?1",
            [[&[0_u8][..], id.as_bytes()].concat()],
        )
        .unwrap();
    connection
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    drop(connection);
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    let codes: BTreeSet<&str> = report
        .findings
        .iter()
        .map(|finding| finding.code.as_str())
        .collect();
    assert!(
        codes.contains("sqlite_integrity_failure") && codes.contains("current_reference_invalid"),
        "{:#?}",
        report.findings
    );
}

/// A replay decodes the stored receipt; another request digest is a replay
/// mismatch even when the receipt does not decode; a receipt that does not
/// decode exactly, or disagrees with the batch, is corruption, which fsck
/// reports too.
#[test]
fn replays_decode_the_receipt_and_refuse_damaged_ones() {
    let root = TestRoot::new("compact-receipt");
    create(&root.0, "compact-receipt");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (_lane, batch) = Lane::begin("compact-receipt", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    assert!(repository.apply_batch(&batch).unwrap().was_replay());
    drop(repository);
    let id = batch.transaction_id().as_str().to_owned();
    let key = text_receipt_key(&id);
    let (digest, original): (Vec<u8>, Vec<u8>) = sql(&root.0)
        .query_row(
            "SELECT request_digest,receipt FROM applied_transactions WHERE transaction_key=?1",
            [&key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(digest, batch.request_digest().as_bytes().to_vec());
    assert_eq!(original[..2], [1, 1]);
    // Version, outcome, four one-byte counts, then the 8-byte tag.
    let head = original.len() - 8;
    assert!(
        original[2..head].iter().all(|byte| *byte < 0x7f),
        "{original:?}"
    );
    let set = |digest: &[u8], receipt: &[u8]| {
        let connection = sql(&root.0);
        connection
            .execute(
                "UPDATE applied_transactions SET request_digest=?1,receipt=?2 WHERE transaction_key=?3",
                rusqlite::params![digest, receipt, key],
            )
            .unwrap();
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
    };
    let replay = || NativeScmRepository::new(&root.0).apply_batch(&batch);
    set(&[0; 32], &[9; 14]);
    assert_eq!(replay().unwrap_err().code(), "transaction_replay_mismatch");
    let mut padded = original[..head].to_vec();
    padded[head - 1] |= 0x80;
    padded.push(0);
    padded.extend_from_slice(&original[head..]);
    let mut miscounted = original.clone();
    miscounted[2] += 1;
    let mut versioned = original.clone();
    versioned[0] = 2;
    let mut outcome = original.clone();
    outcome[1] = 0;
    for damaged in [
        padded,
        miscounted,
        versioned,
        outcome,
        [original.as_slice(), &[0]].concat(),
    ] {
        set(&digest, &damaged);
        assert_eq!(replay().unwrap_err().code(), "corruption", "{damaged:?}");
    }
    set(&digest, &original);
    assert!(replay().unwrap().was_replay());
    assert_fsck_clean(&root.0);
    // A damaged transaction id: the same content under the id the row now
    // carries is corruption, not a replay; the request digest does not cover
    // the id, the receipt's tag does.
    let moved = format!("{id}-moved");
    let same_content = under(&batch, &moved);
    assert_eq!(same_content.request_digest(), batch.request_digest());
    let connection = sql(&root.0);
    connection
        .execute(
            "UPDATE applied_transactions SET transaction_key=?1 WHERE transaction_key=?2",
            rusqlite::params![text_receipt_key(moved.as_str()), key],
        )
        .unwrap();
    connection
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    drop(connection);
    assert_eq!(
        NativeScmRepository::new(&root.0)
            .apply_batch(&same_content)
            .unwrap_err()
            .code(),
        "corruption"
    );
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    assert!(
        report.findings.iter().any(|finding| {
            finding.code == FsckFindingCode::SqliteIntegrityFailure
                && finding.entity_id.as_deref() == Some(moved.as_str())
        }),
        "{:#?}",
        report.findings
    );
}
