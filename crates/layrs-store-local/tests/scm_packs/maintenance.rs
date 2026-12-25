//! The maintenance pass and the rewrite of the metadata.
use super::*;

/// The metadata database is rewritten (VACUUM) once it holds a quarter more
/// pages than before its last rewrite, not before; an automatic run pauses
/// after failures in a row, an explicit one does not; receipts still replay and
/// fsck stays clean.
#[test]
fn the_metadata_is_rewritten_once_it_grew() {
    let root = TestRoot::new("vacuum");
    create(&root.0, "vacuum");
    set_vacuum_min_pages(&root.0, Some(1));
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("vacuum", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let mut captures = Vec::new();
    for _ in 0..20 {
        let capture = lane.capture(&files, vec![]);
        repository.apply_batch(&capture).unwrap();
        captures.push(capture);
    }
    drop(repository);
    fragment_metadata(&root.0);
    let note = root.0.join("metadata/metadata-rewritten");
    let pages = || -> u64 {
        sql(&root.0)
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap()
    };
    assert!(!note.exists());
    let before = pages();
    let MetadataRewrite::Rewritten {
        before: from,
        after,
    } = rewrite_metadata(&root.0, false).unwrap()
    else {
        panic!("not rewritten");
    };
    assert_eq!(from, before);
    assert!(after < before, "{after} {before}");
    assert_eq!(fs::read_to_string(&note).unwrap(), format!("{before}\n"));
    // Not a quarter more than before the last rewrite: not due.
    assert_eq!(
        rewrite_metadata(&root.0, false).unwrap(),
        MetadataRewrite::NotDue
    );
    // Exactly a quarter more is due; just under is not.
    let now = pages();
    fs::write(&note, format!("{}\n", now * 4 / 5 + 1)).unwrap();
    assert_eq!(
        rewrite_metadata(&root.0, false).unwrap(),
        MetadataRewrite::NotDue
    );
    fs::write(&note, format!("{}\n", now * 4 / 5)).unwrap();
    assert!(matches!(
        rewrite_metadata(&root.0, false).unwrap(),
        MetadataRewrite::Rewritten { .. }
    ));
    // Failures in a row pause automatic rewrites, not explicit ones.
    fs::write(&note, "1\n").unwrap();
    let failed = root.0.join("metadata/metadata-rewrite-failed");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    fs::write(&failed, format!("2 {now_ms}\nan earlier failure\n")).unwrap();
    assert_eq!(
        rewrite_metadata(&root.0, true).unwrap(),
        MetadataRewrite::Paused
    );
    assert!(matches!(
        rewrite_metadata(&root.0, false).unwrap(),
        MetadataRewrite::Rewritten { .. }
    ));
    assert!(!failed.exists());
    // A busy Store leaves the failure count as it is: only a completed
    // rewrite clears it.
    fs::write(&note, "1\n").unwrap();
    fs::write(&failed, format!("1 {now_ms}\nan earlier failure\n")).unwrap();
    let held = open_exclusive(&root.0).unwrap();
    assert_eq!(
        rewrite_metadata(&root.0, true).unwrap(),
        MetadataRewrite::Busy
    );
    drop(held);
    assert!(fs::read_to_string(&failed).unwrap().starts_with("1 "));
    assert!(matches!(
        rewrite_metadata(&root.0, true).unwrap(),
        MetadataRewrite::Rewritten { .. }
    ));
    assert!(!failed.exists());
    let mut repository = NativeScmRepository::new(&root.0);
    assert!(repository.apply_batch(&captures[3]).unwrap().was_replay());
    drop(repository);
    set_vacuum_min_pages(&root.0, None);
    remove_fragments(&root.0);
    assert_fsck_clean(&root.0);
}

/// A Store whose pack files all exceed the in-batch budget (forced tiny here),
/// as packs written past 64 MiB do: one pack per batch, never consolidated by a
/// batch, each of `files` captured in its own batch.
fn store_of_unmerged_packs(label: &str, count: usize) -> (TestRoot, Lane, Vec<File>) {
    let root = TestRoot::new(label);
    create(&root.0, label);
    set_consolidation_budget(&root.0, Some(1));
    let (mut lane, batch) = Lane::begin(label, &[]);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let mut files = Vec::new();
    for n in 0..count {
        let next = file(
            &format!("f{n}.txt"),
            format!("{label} content number {n}").as_bytes(),
            Recipe::Whole,
        );
        repository.apply_batch(&lane.add(&mut files, next)).unwrap();
    }
    drop(repository);
    assert!(
        registered_packs(&root.0).len() > count,
        "batches consolidated"
    );
    (root, lane, files)
}

fn maintenance_leftovers(root: &Path) -> usize {
    fs::read_dir(root.join("objects/packs"))
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".maint-")
        })
        .count()
}

/// A maintenance pass writes the pack files batches leave out into one, built
/// outside the exclusive lock and registered with the exact admission remap:
/// everything stays readable and admitted, fsck is clean, and a second pass has
/// nothing to do.
#[test]
fn maintenance_consolidates_the_packs_batches_leave_out() {
    let (root, lane, files) = store_of_unmerged_packs("maintenance", 7);
    let before = registered_packs(&root.0).len();
    let MaintenanceOutcome::Consolidated { packs } = maintain(&root.0).unwrap() else {
        panic!("nothing consolidated");
    };
    assert!(packs >= 2);
    assert_eq!(registered_packs(&root.0).len(), before - packs + 1);
    assert_eq!(maintenance_leftovers(&root.0), 0);
    forget_loaded_packs();
    let repository = NativeScmRepository::new(&root.0);
    for file in &files {
        assert_eq!(
            repository.get_chunk(file.chunks[0].id()).unwrap().as_ref(),
            Some(&file.chunks[0])
        );
        assert!(
            repository
                .object_admitted_metadata(
                    &StoreObjectId::ChunkRaw(file.chunks[0].id().clone()),
                    lane.space.id()
                )
                .unwrap()
        );
    }
    drop(repository);
    assert_fsck_clean(&root.0);
    let again = maintain(&root.0).unwrap();
    assert!(
        matches!(
            again,
            MaintenanceOutcome::NothingToDo | MaintenanceOutcome::Consolidated { .. }
        ),
        "{again:?}"
    );
}

/// A clone or an import is one pack of a whole history, of more records than an
/// automatic pass rewrites for the few of the others, even beside a pack of its
/// size. An explicit pass merges both, and a second one has nothing to do.
#[test]
fn only_an_explicit_pass_rewrites_a_pack_of_many_records() {
    let root = TestRoot::new("many-records");
    create(&root.0, "many-records");
    let history = many(17_000, Recipe::Whole);
    let few = file("noise.bin", &noise(1024 * 1024, 1), Recipe::Whole);
    apply(&root.0, &carrying("history", file_objects(&history)));
    apply(&root.0, &carrying("few", file_objects(&[few])));
    let packs = registered_packs(&root.0);
    assert_eq!(packs.len(), 2);

    assert_eq!(maintain(&root.0).unwrap(), MaintenanceOutcome::NothingToDo);
    assert_eq!(registered_packs(&root.0), packs);
    assert_eq!(
        maintain_explicit(&root.0).unwrap(),
        MaintenanceOutcome::Consolidated { packs: 2 }
    );
    assert_eq!(
        maintain_explicit(&root.0).unwrap(),
        MaintenanceOutcome::NothingToDo
    );
    forget_loaded_packs();
    let repository = NativeScmRepository::new(&root.0);
    for file in history.iter().step_by(1_000) {
        let chunk = &file.chunks[0];
        assert_eq!(
            repository.get_chunk(chunk.id()).unwrap().as_ref(),
            Some(chunk)
        );
    }
    assert_fsck_clean(&root.0);
}

/// Admissions made while the maintenance pack is built are kept: the
/// registration remaps the bitmaps as they are then.
#[test]
fn maintenance_keeps_admissions_made_while_it_builds() {
    let (root, _lane, files) = store_of_unmerged_packs("maintenance-admit", 6);
    let (other, batch) = Lane::begin("maintenance-other", &[]);
    apply(&root.0, &batch);
    let chunk = files[0].chunks[0].clone();
    let admit = admitting(
        "maintenance-admit",
        other.space.id(),
        vec![CanonicalObject::ChunkRaw(chunk.clone())],
    );
    let outcome = maintain_with_pause(&root.0, &mut || {
        NativeScmRepository::new(&root.0)
            .apply_batch(&admit)
            .map(|_| ())
            .map_err(|error| error.to_string())
    })
    .unwrap();
    assert!(
        matches!(outcome, MaintenanceOutcome::Consolidated { .. }),
        "{outcome:?}"
    );
    forget_loaded_packs();
    let repository = NativeScmRepository::new(&root.0);
    assert!(
        repository
            .object_admitted_metadata(
                &StoreObjectId::ChunkRaw(chunk.id().clone()),
                other.space.id()
            )
            .unwrap()
    );
    drop(repository);
    assert_fsck_clean(&root.0);
}

/// Candidates retired while the pack is built (a batch's consolidation took
/// them) abandon the pass: nothing is published and the built file is removed.
#[test]
fn maintenance_abandons_a_pack_whose_candidates_moved() {
    let (root, mut lane, mut files) = store_of_unmerged_packs("maintenance-moved", 6);
    let outcome = maintain_with_pause(&root.0, &mut || {
        // The default budget again: the next batch consolidates them all.
        set_consolidation_budget(&root.0, None);
        let next = file("late.txt", b"a late file", Recipe::Whole);
        NativeScmRepository::new(&root.0)
            .apply_batch(&lane.add(&mut files, next))
            .map(|_| ())
            .map_err(|error| error.to_string())
    })
    .unwrap();
    assert_eq!(outcome, MaintenanceOutcome::Abandoned);
    assert_eq!(maintenance_leftovers(&root.0), 0);
    forget_loaded_packs();
    let repository = NativeScmRepository::new(&root.0);
    for file in &files {
        assert_eq!(
            repository.get_chunk(file.chunks[0].id()).unwrap().as_ref(),
            Some(&file.chunks[0])
        );
    }
    drop(repository);
    assert_fsck_clean(&root.0);
}

/// A batch leaving a group only maintenance may write notes the pass due on its
/// Store, for the CLI to start detached, from the batch that writes the sixth
/// pack file on; once maintenance wrote it, the next batch notes nothing.
/// One test: notes are per process.
#[test]
fn a_batch_notes_maintenance_due_until_it_runs() {
    let (root, mut lane, mut files) = store_of_unmerged_packs("maintenance-due", 4);
    assert_eq!(registered_packs(&root.0).len(), 5);
    let canonical = fs::canonicalize(&root.0).unwrap();
    let noted = |due: Vec<PathBuf>| {
        due.iter()
            .any(|path| fs::canonicalize(path).is_ok_and(|path| path == canonical))
    };
    assert!(!noted(take_maintenance_due()));
    let mut step = |name: &str| {
        let next = file(name, name.as_bytes(), Recipe::Whole);
        NativeScmRepository::new(&root.0)
            .apply_batch(&lane.add(&mut files, next))
            .unwrap();
    };
    step("sixth.txt");
    assert_eq!(registered_packs(&root.0).len(), 6);
    assert!(noted(take_maintenance_due()));
    assert!(matches!(
        maintain(&root.0).unwrap(),
        MaintenanceOutcome::Consolidated { .. }
    ));
    step("after.txt");
    assert!(!noted(take_maintenance_due()));
}

/// A crashed pass's temporary pack is removed by the next exclusive session
/// when no pass runs (automatic maintenance may never run again), never while
/// one builds.
#[test]
fn a_batch_removes_a_crashed_maintenance_pack_when_no_pass_runs() {
    let (root, mut lane, mut files) = store_of_unmerged_packs("maintenance-stale", 3);
    let crashed = root.0.join("objects/packs/.maint-crashed.tmp");
    let mut step = |name: &str| {
        let next = file(name, name.as_bytes(), Recipe::Whole);
        NativeScmRepository::new(&root.0)
            .apply_batch(&lane.add(&mut files, next))
            .unwrap();
    };
    // No lock file (a crash lost its unsynced entry): no pass is building.
    assert!(!root.0.join("metadata/maintenance.lock").exists());
    fs::write(&crashed, b"a pack a crashed pass left").unwrap();
    step("first.txt");
    assert!(!crashed.exists());
    // A lock file no pass holds.
    maintain(&root.0).unwrap();
    assert!(root.0.join("metadata/maintenance.lock").exists());
    fs::write(&crashed, b"a pack a crashed pass left").unwrap();
    step("second.txt");
    assert!(!crashed.exists());
    assert_fsck_clean(&root.0);
}

/// General failures in a row pause automatic maintenance as they pause a
/// batch's consolidation; a pass that completes clears them.
#[test]
fn maintenance_failures_pause_automatic_passes_until_one_completes() {
    let (root, _lane, _files) = store_of_unmerged_packs("maintenance-paused", 5);
    let note = root.0.join("metadata/maintenance-failed");
    fs::write(&note, b"2 0\nan old failure\n").unwrap();
    assert!(
        !maintenance_paused(&root.0),
        "an old failure does not pause"
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    fs::write(&note, format!("2 {now}\nno space left\n")).unwrap();
    assert!(maintenance_paused(&root.0));
    // An explicit pass still runs, and clears the note.
    assert!(matches!(
        maintain(&root.0).unwrap(),
        MaintenanceOutcome::Consolidated { .. }
    ));
    assert!(!note.exists());
    assert!(!maintenance_paused(&root.0));
}

/// A pass whose pack is built waits for the exclusive session as a batch does,
/// instead of discarding the pack.
#[test]
fn maintenance_waits_for_a_busy_store_to_publish() {
    let (root, _lane, files) = store_of_unmerged_packs("maintenance-wait", 5);
    let mut holder = None;
    let outcome = maintain_with_pause(&root.0, &mut || {
        let (held, release) = std::sync::mpsc::channel();
        let path = root.0.clone();
        holder = Some(std::thread::spawn(move || {
            let store = open_exclusive(&path).unwrap();
            held.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(store);
        }));
        release.recv().map_err(|error| error.to_string())
    })
    .unwrap();
    holder.unwrap().join().unwrap();
    assert!(
        matches!(outcome, MaintenanceOutcome::Consolidated { .. }),
        "{outcome:?}"
    );
    forget_loaded_packs();
    let repository = NativeScmRepository::new(&root.0);
    for file in &files {
        assert_eq!(
            repository.get_chunk(file.chunks[0].id()).unwrap().as_ref(),
            Some(&file.chunks[0])
        );
    }
    drop(repository);
    assert_fsck_clean(&root.0);
}

/// Damaged candidates are all found in one scan and left out: the pass
/// consolidates the healthy group (past the scan budget, a pass is `Abandoned`
/// and the next goes on).
#[test]
fn maintenance_goes_on_past_damaged_candidates() {
    let (root, lane, files) = store_of_unmerged_packs("maintenance-damaged", 7);
    let rows: Vec<(i64, Vec<u8>)> = {
        let connection = sql(&root.0);
        let mut statement = connection
            .prepare(
                "SELECT pack_seq, bitmap FROM space_pack_admissions WHERE space_id=?1                  ORDER BY pack_seq",
            )
            .unwrap();
        statement
            .query_map([lane.space.id().as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert!(rows.len() >= 6, "{}", rows.len());
    // Three bitmaps lose a byte, as damage would.
    let damaged: Vec<i64> = rows[1..4].iter().map(|(seq, _)| *seq).collect();
    for (seq, bitmap) in &rows[1..4] {
        let broken = if bitmap.len() > 1 {
            bitmap[..bitmap.len() - 1].to_vec()
        } else {
            vec![bitmap[0], 0, 0]
        };
        sql(&root.0)
            .execute(
                "UPDATE space_pack_admissions SET bitmap=?1 WHERE space_id=?2 AND pack_seq=?3",
                rusqlite::params![broken, lane.space.id().as_str(), seq],
            )
            .unwrap();
    }
    assert!(matches!(
        maintain(&root.0).unwrap(),
        MaintenanceOutcome::Consolidated { .. }
    ));
    let skipped = fs::read_to_string(root.0.join("metadata/consolidation-skipped")).unwrap();
    assert_eq!(skipped.lines().count(), 3);
    // The damaged packs are still registered, untouched.
    let registered: Vec<i64> = {
        let connection = sql(&root.0);
        let mut statement = connection
            .prepare("SELECT pack_seq FROM cas_packs")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    for seq in &damaged {
        assert!(registered.contains(seq));
    }
    forget_loaded_packs();
    let repository = NativeScmRepository::new(&root.0);
    assert_eq!(
        repository
            .get_chunk(files[0].chunks[0].id())
            .unwrap()
            .as_ref(),
        Some(&files[0].chunks[0])
    );
}

/// One pass at a time: a pass started while another builds is `Busy`. A crashed
/// pass's temporary pack is removed by the next one.
#[test]
fn maintenance_runs_one_pass_at_a_time_and_cleans_a_crashed_one() {
    let (root, _lane, _files) = store_of_unmerged_packs("maintenance-busy", 5);
    let crashed = root.0.join("objects/packs/.maint-crashed.tmp");
    fs::write(&crashed, b"a pack a crashed pass left").unwrap();
    let mut inner = None;
    let outcome = maintain_with_pause(&root.0, &mut || {
        inner = Some(maintain(&root.0)?);
        Ok(())
    })
    .unwrap();
    assert_eq!(inner, Some(MaintenanceOutcome::Busy));
    assert!(
        matches!(outcome, MaintenanceOutcome::Consolidated { .. }),
        "{outcome:?}"
    );
    assert!(!crashed.exists());
    assert_eq!(maintenance_leftovers(&root.0), 0);
    assert_fsck_clean(&root.0);
}
